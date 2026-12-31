#!/usr/bin/env python3
"""Build an isolated host registry and exercise a required coded extension."""
import argparse
import copy
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

import run

ROOT = Path(run.ROOT)
OUT = ROOT / "target/episode-host"
BASE = "http://hl7.org/fhir/StructureDefinition/"
HOST = "https://fhir.example.net/"
EXT = HOST + "StructureDefinition/episode-phase"
SYSTEM = HOST + "CodeSystem/phase"
SET = HOST + "ValueSet/phase"


def definition(kind, name, url):
    base = json.loads((ROOT / f"conformance/package-r4/package/StructureDefinition-{kind}.json").read_text())
    return dict(resourceType="StructureDefinition", id=url.split("/")[-1], name=name,
                url=url, status="active", kind=base["kind"], abstract=False, type=kind,
                fhirVersion="4.0.1", derivation="constraint", baseDefinition=BASE + kind,
                snapshot=base["snapshot"])


def package(folder, resources):
    def write(resource):
        path = folder / (resource["resourceType"] + "-" + resource["id"] + ".json")
        path.write_text(json.dumps(resource))
        return path

    cs = write(dict(resourceType="CodeSystem", id="phase", url=SYSTEM, status="active", caseSensitive=True,
                    content="complete", concept=[dict(code="review", display="Review")]))
    vs = write(dict(resourceType="ValueSet", id="phase", url=SET, status="active",
                    compose={"include": [{"system": SYSTEM}]}))
    ext = definition("Extension", "EpisodePhase", EXT)
    ext["context"] = [dict(type="element", expression=t) for t in resources]
    elements = ext["snapshot"]["element"]
    elements[2]["max"] = "0"
    elements[3]["fixedUri"] = EXT
    elements[4].update(min=1, type=[dict(code="Coding")], binding=dict(strength="required", valueSet=SET))
    write(ext)
    for kind in resources:
        sd = definition(kind, "Tracked" + kind, HOST + "StructureDefinition/tracked-" + kind)
        elements = sd["snapshot"]["element"]
        for e in elements:
            # The host exposes all top-level fields used by the fixtures.
            if e["path"].split(".")[-1].removesuffix("[x]") in resources[kind]:
                e["mustSupport"] = True
        i = next(i for i, e in enumerate(elements) if e["path"] == kind + ".extension")
        elements[i]["slicing"] = dict(discriminator=[dict(type="value", path="url")], rules="open")
        phase = dict(id=kind+".extension:phase", path=kind+".extension", sliceName="phase",
                     min=1, max="1", type=[dict(code="Extension", profile=[EXT])])
        elements.insert(i+1, phase)
        write(sd)
    return cs, vs


def build(work, folder):
    # Neither the host's registry nor its invariant table should be replaced
    # by test profiles. Only the copy is changed.
    for path in ["Cargo.toml", "rustfmt.toml"]:
        shutil.copy(ROOT / path, work)
    for path in ["crates", "scripts", "tools"]:
        shutil.copytree(ROOT / path, work / path)
    (work / "conformance").symlink_to(ROOT / "conformance", target_is_directory=True)
    subprocess.run(["scripts/gen-host-profiles.sh", folder], cwd=work, check=True)
    subprocess.run(["cargo", "build", "-q", "-p", "fhir-pods-cli", "--features", "host-profiles",
                    "--target-dir", OUT / "build"], cwd=work, check=True)
    return OUT / "build/debug/fhir-pods"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--wasm", action="store_true", help="also build and check the host WASM artifact")
    args = parser.parse_args()
    resources = json.loads((ROOT / "conformance/lowering/episode.json").read_text())
    OUT.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="episode-host-") as tmp:
        work = Path(tmp)
        folder = work / "package"
        folder.mkdir()
        cs, vs = package(folder, resources)
        table = OUT / "terminology.txt"
        with table.open("w") as stream:
            subprocess.run([sys.executable, ROOT / "tools/compile_valueset.py", cs, vs], stdout=stream, check=True)
        cli = build(work, folder)
        files = {}
        for kind, inputs in resources.items():
            url = HOST + "StructureDefinition/tracked-" + kind
            for case in ["review", "unknown", "missing"]:
                data = copy.deepcopy(inputs)
                if case != "missing":
                    data.setdefault("extension", []).append(dict(url=EXT, valueCoding=dict(system=SYSTEM, code=case)))
                result = subprocess.run([cli, "lower", url, "--terminology", table],
                                        input=json.dumps(data), text=True, capture_output=True)
                out = json.loads(result.stdout)
                issues = out["validation"]["issues"]
                expected = case == "review"
                assert result.returncode == int(not expected) and out["validation"]["valid"] == expected, (kind, case, out)
                assert not any(i["id"] in ("profile.unknown", "binding.unknown") for i in issues), issues
                if case == "unknown":
                    assert any(i["id"] == "binding.not-member" for i in issues), issues
                if expected:
                    assert out["resource"]["extension"] == data["extension"]
                    lift = subprocess.check_output([cli, "lift", url, "--terminology", table],
                                                   input=json.dumps(out["resource"]), text=True)
                    slots = json.loads(lift)["inputs"]
                    assert slots["extension:phase"] == data["extension"][-1]
                    assert slots.get("extension", []) == data["extension"][:-1]
                    replay = subprocess.check_output([cli, "lower", url, "--terminology", table],
                                                     input=json.dumps(slots), text=True)
                    assert json.loads(replay)["resource"]["extension"] == data["extension"]
                path = OUT / f"{kind}-{case}.json"
                path.write_text(json.dumps(out["resource"]))
                files[str(path)] = "valid" if expected else "invalid"
        print(f"{len(files)} host CLI verdicts passed", flush=True)
        if args.wasm:
            subprocess.run(["scripts/build-wasm.sh"], cwd=work, check=True,
                           env=dict(os.environ, FEATURES="host-profiles"))
            subprocess.run(["node", "--input-type=module", "-", work / "pods/wasm/dist/fhir_pods.wasm",
                            table, *files], cwd=ROOT, check=True, text=True, input="""
import { readFileSync } from "node:fs";
import assert from "node:assert/strict";
import { instantiate } from "./pods/wasm/src/index.js";
const [wasm, table, ...files] = process.argv.slice(2);
const pod = await instantiate(readFileSync(wasm));
assert.equal(pod.loadTerminology(readFileSync(table, "utf8")), true);
for (const file of files) {
  const json = readFileSync(file, "utf8");
  const result = pod.validate(json);
  assert.equal(result.valid, file.endsWith("-review.json"), file + JSON.stringify(result.issues));
  if (result.valid) {
    const resource = JSON.parse(json);
    const url = resource.meta.profile[0];
    const lowered = pod.lower(url, pod.lift(url, json).inputs);
    assert.equal(lowered.validation.valid, true);
    assert.deepEqual(lowered.resource.extension, resource.extension);
  }
  assert.ok(!result.issues.some(i => ["profile.unknown", "binding.unknown"].includes(i.id)));
}
console.log(files.length, "host WASM verdicts passed");
""")
        run.IGS = run.IGS + [str(folder)]
        run.CORPUS = str(OUT)
        oracle = run.oracle_batch(list(files))
        failures = {Path(f).name: oracle.get(Path(f).name) for f, expected in files.items()
                    if oracle.get(Path(f).name, ("missing",))[0] != expected}
        if failures:
            raise ValueError(f"{len(failures)} oracle failures: {list(failures.items())[:3]}")
        print(f"{len(files)} host verdicts agreed with validator_cli")


if __name__ == "__main__":
    main()
