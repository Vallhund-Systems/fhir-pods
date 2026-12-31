#!/usr/bin/env python3
"""Exercise every pinned US Core resource via CLI and the release oracle.

Run after the package cache and validator_cli.jar are present. Published
examples and their derived resources remain in the ignored target directory.
"""
from collections import defaultdict
import json
from pathlib import Path
import subprocess

import run

ROOT = Path(run.ROOT)
PKG = ROOT / "conformance/package-us/package"
OUT = ROOT / "target/us-core"
CLI = ROOT / "target/debug/fhir-pods"
US = "http://hl7.org/fhir/us/core/StructureDefinition/"


def cli(*args, data=None, status=0):
    result = subprocess.run([CLI, *args], input=json.dumps(data), capture_output=True, text=True)
    if result.returncode != status:
        raise ValueError(f"{args} exit {result.returncode}: {result.stderr or result.stdout[-1500:]}")
    return json.loads(result.stdout)


def examples():
    by_profile = defaultdict(list)
    for path in sorted((PKG / "example").glob("*.json")):
        resource = json.loads(path.read_text())
        for url in resource.get("meta", {}).get("profile", []):
            by_profile[url.split("|")[0]].append((path.stem, resource))
    # No direct examples in 6.1.0. Exercise both independently.
    vital = json.loads((PKG / "example/Observation-heart-rate.json").read_text())
    role = {"resourceType": "PractitionerRole", "organization": {"reference": "Organization/org"},
            "telecom": [{"system": "phone", "value": "555"}]}
    for suffix, resource in [("vital-signs", vital), ("practitionerrole", role)]:
        url = US + "us-core-" + suffix
        resource["meta"] = {"profile": [url]}
        by_profile[url].append((suffix, resource))
    return by_profile


def demographics(url, patient, inputs):
    slots = {s["path"]: s for s in cli("slots", url)["slots"]}
    names = {"race", "ethnicity", "tribalAffiliation", "birthsex", "sex", "genderIdentity"}
    paths = {"extension:" + name for name in names}
    assert set(k for k in inputs if k.startswith("extension:")) == paths
    assert "extension" not in inputs
    bare = {k: v for k, v in inputs.items() if k not in paths}
    assert "extension" not in cli("lower", url, data=bare)["resource"]
    for key in sorted(paths):
        slot = slots[key]
        assert slot["type"] == "Extension" and slot["min"] == 0
        repeating = key in ("extension:tribalAffiliation", "extension:genderIdentity")
        assert slot["max"] == (None if repeating else 1)
        canonical = slot["fixed"][0]["value"]
        original = next(e for e in patient["extension"] if e["url"] == canonical)
        value = {k: v for k, v in original.items() if k != "url"}
        data = dict(bare, **{key: [value, value] if repeating else value})
        one = cli("lower", url, data=data)["resource"]
        assert one["extension"] == [original] * (2 if repeating else 1)
        cli("validate", data=one)
        again = cli("lift", url, data=one)["inputs"]
        assert again[key] == ([original, original] if repeating else original)
        exported = cli("export", "us", data={"resources": [one], "document": False})
        assert exported["resources"][0]["resource"]["extension"] == one["extension"]
        bad = cli("lower", url, data=dict(bare, **{key: {"valueBoolean": True}}), status=1)
        assert not bad["validation"]["valid"]
        cli("validate", data=bad["resource"], status=1)


def same_content(source, output, field=""):
    """Match each object including all supplied displays and text.
    Lowering may add Coding.display and reorder sliced arrays.
    """
    if isinstance(source, dict):
        if not isinstance(output, dict):
            return False
        allowed = {"display"} if "code" in source and "system" in source else set()
        return (not (output.keys() - source.keys() - allowed) and
                all(k in output and same_content(v, output[k], k) for k, v in source.items()))
    if isinstance(source, list):
        if not isinstance(output, list) or len(source) != len(output):
            return False
        if field not in {"coding", "category", "component", "class"}:
            return all(same_content(a, b) for a, b in zip(source, output))
        remaining = list(output)
        for item in source:
            for i, candidate in enumerate(remaining):
                if same_content(item, candidate):
                    remaining.pop(i)
                    break
            else:
                return False
        return True
    return type(source) is type(output) and source == output


def check(url, resource):
    cli("validate", data=resource)
    lifted = cli("lift", url, data=resource)
    lowered = cli("lower", url, data=lifted["inputs"])["resource"]
    cli("validate", data=lowered)
    if resource["resourceType"] == "Patient":
        for field in ("extension", "identifier", "active", "deceasedDateTime", "_gender"):
            assert lowered.get(field) == resource.get(field), field

    def export(source):
        result = cli("export", "us", data={"document": False, "resources": [source]})
        item = result["resources"][0]
        assert item["profile"]["url"] == url, item
        assert not item["extras"], item["extras"]
        assert item["also"] is None and not item["alsoMissing"]
        assert item["resource"]["meta"]["profile"] == [url]
        return item

    exported = export(resource)["resource"]
    assert same_content(resource, exported), resource.get("id")
    # The same result must still report the missing performer when
    # requesting an IPS. Inspect the resource verdict independently of
    # offline document issues such as ambiguous pregnancy slices.
    needs_performer = (url in (US + "us-core-observation-lab", US + "us-core-observation-clinical-result")
                       and "performer" not in resource
                       and any(c.get("code") in ("laboratory", "imaging")
                               for cat in resource.get("category", []) for c in cat.get("coding", [])))
    if needs_performer:
        assert exported == resource
        checked = cli("export", "us", data={"resources": [resource], "document": False,
                                             "checkDocumentProfiles": True}, status=1)
        assert not checked["document"] and checked["resources"][0]["alsoMissing"] == ["performer"]
        patient = json.loads((PKG / "example/Patient-example.json").read_text())
        patient["id"] = resource["subject"]["reference"].split("/")[-1]
        record = {"document": True, "resources": [patient, resource],
                  "author": "Patient/" + patient["id"], "date": "2026-12-23T12:00:00Z"}
        incomplete = cli("export", "us", data=record, status=1)["resources"][1]
        assert "/uv/ips/" in incomplete["also"]["url"]
        assert incomplete["alsoMissing"] == ["performer"]
        assert not incomplete["validation"]["valid"]
        assert any(i["path"] == "Observation.performer" and i["severity"] == "error"
                   for i in incomplete["validation"]["issues"])
    kind = resource["resourceType"]
    if kind in {"CarePlan", "CareTeam", "Goal", "Encounter", "ServiceRequest", "Procedure", "Patient"}:
        # Check the actual region-neutral route too. Same bytes of data
        # (object key order aside) as the declared output sent to the oracle.
        base = "http://hl7.org/fhir/StructureDefinition/" + kind
        base_inputs = cli("lift", base, data=resource)
        assert not base_inputs["extras"]
        record = cli("lower", base, data=base_inputs["inputs"])["resource"]
        assert record["meta"]["profile"] == [base]
        assert export(record)["resource"] == exported
    if kind == "Patient":
        assert exported["extension"] == resource["extension"]
        assert exported["identifier"] == resource["identifier"]
        if resource["id"] == "example":
            demographics(url, resource, lifted["inputs"])
            summary = cli("export", "us", data={"resources": [resource], "author": "Patient/example",
                                                 "date": "2026-12-23T12:00:00Z"})["document"]
            assert summary["kind"] == "ips" and not summary["omitted"]
            entries = summary["document"]["entry"]
            assert entries[0]["resource"]["resourceType"] == "Composition"
            assert entries[1]["resource"]["extension"] == resource["extension"]
    cli("validate", data=exported)
    return (lowered, exported), needs_performer


def main():
    subprocess.run(["cargo", "build", "-q", "-p", "fhir-pods-cli"], cwd=ROOT, check=True)
    OUT.mkdir(parents=True, exist_ok=True)
    assert json.loads((PKG / "package.json").read_text())["version"] == "6.1.0"
    registry = {p["url"] for p in cli("profiles")["profiles"]}
    sources = examples()
    files = []
    profiles = performer_checks = 0
    for definition in sorted(PKG.glob("StructureDefinition-*.json")):
        sd = json.loads(definition.read_text())
        url = sd["url"]
        assert url in registry, url
        if sd["kind"] != "resource":
            continue
        profiles += 1
        assert cli("slots", url)["slots"] and sources[url], url
        for name, source in sources[url]:
            try:
                outputs, checked = check(url, source)
                performer_checks += int(checked)
                for operation, output in zip(("lower", "export"), outputs):
                    path = OUT / f"{sd['id']}-{name}-{operation}.json"
                    path.write_text(json.dumps(output))
                    files.append(str(path))
            except Exception as error:
                raise ValueError(f"{url} {name}: {error}") from error
    assert performer_checks == 27, performer_checks
    assert profiles == 49 and len(files) == 352, (profiles, len(files))
    run.CORPUS = str(OUT)
    oracle = run.oracle_batch(files)
    failed = {Path(p).name: oracle.get(Path(p).name) for p in files
              if oracle.get(Path(p).name, ("missing",))[0] != "valid"}
    if failed:
        raise ValueError(f"{len(failed)} oracle failures: {list(failed.items())[:4]}")
    print(f"{profiles} US Core profiles, {len(files)} lower/export outputs accepted by both validators")


if __name__ == "__main__":
    main()
