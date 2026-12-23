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


def check(url, resource):
    cli("validate", data=resource)
    lifted = cli("lift", url, data=resource)
    lowered = cli("lower", url, data=lifted["inputs"])["resource"]
    cli("validate", data=lowered)
    if resource["resourceType"] == "Patient":
        for field in ("extension", "identifier", "active", "deceasedDateTime", "_gender"):
            assert lowered.get(field) == resource.get(field), field

    def export(source, status):
        result = cli("export", "us", data={"document": False, "resources": [source]}, status=status)
        item = result["resources"][0]
        assert item["profile"]["url"] == url, item
        assert not item["extras"], item["extras"]
        return item

    # IPS requires the actual performer on result observations. First prove
    # the missing field is reported. Then add synthetic host context.
    needs_performer = (url in (US + "us-core-observation-lab", US + "us-core-observation-clinical-result")
                       and "performer" not in resource
                       and any(c.get("code") in ("laboratory", "imaging")
                               for cat in resource.get("category", []) for c in cat.get("coding", [])))
    if needs_performer:
        incomplete = export(resource, 1)
        assert incomplete["alsoMissing"] == ["performer"]
        resource = dict(resource, performer=[{"reference": "Practitioner/synthetic"}])
    exported = export(resource, 0)["resource"]
    if resource["resourceType"] == "Patient":
        assert exported["extension"] == resource["extension"]
        assert exported["identifier"] == resource["identifier"]
    cli("validate", data=exported)
    return lowered, exported


def main():
    subprocess.run(["cargo", "build", "-q", "-p", "fhir-pods-cli"], cwd=ROOT, check=True)
    OUT.mkdir(parents=True, exist_ok=True)
    assert json.loads((PKG / "package.json").read_text())["version"] == "6.1.0"
    registry = {p["url"] for p in cli("profiles")["profiles"]}
    sources = examples()
    files = []
    profiles = 0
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
                for operation, output in zip(("lower", "export"), check(url, source)):
                    path = OUT / f"{sd['id']}-{name}-{operation}.json"
                    path.write_text(json.dumps(output))
                    files.append(str(path))
            except Exception as error:
                raise ValueError(f"{url} {name}: {error}") from error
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
