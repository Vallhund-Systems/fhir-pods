# A procedure episode

Start with [the thirteen base slot inputs](../conformance/lowering/episode.json).
Each top-level key is a type name. Pass the corresponding object to
`lower` with `http://hl7.org/fhir/StructureDefinition/` plus that name.
For example, the following commands create an episode and inspect its slots.

```sh
profile=http://hl7.org/fhir/StructureDefinition/EpisodeOfCare
fhir-pods slots "$profile"
echo '{"id":"episode","status":"active","patient":"Patient/p"}' | fhir-pods lower "$profile"
```

Give backbones as complete JSON objects in arrays where the base repeats.
Use concrete choice names such as `definitionCanonical` inside a plan action.
Inspect validation, including warnings, before accepting the resource.
An empty reference lookup cannot establish the target's conformance. Supply
the resources in a Bundle or load targets into the validator's resource store
for checks that need resolution.

- Link `Encounter.episodeOfCare[]` directly. For CarePlan, Appointment,
  Communication, Consent, Flag, Goal, Procedure and ServiceRequest, the
  compiled extension accepts an episode reference in the resource's
  `extension` array. Use the canonical
  `http://hl7.org/fhir/StructureDefinition/workflow-episodeOfCare` and
  `valueReference`. Other types have their own contexts. For example, the
  extension cannot attach to PlanDefinition.
- Use an actual subject, order, encounter or other supported link where
  appropriate. PlanDefinition and ActivityDefinition describe reusable
  definitions. References to instances and canonicals for definitions serve
  different purposes.
- Lower base Provenance with `target` references to the records, a
  `recorded` instant and `agent` entries with `who`. US Core Provenance
  adds requirements. Check the selected profile and review the
  [US export contract](scope.md#us-core-records).

## Host definition package

Use the pinned package cache from [development](../README.md#development).
The generator reads an unpacked directory of JSON files, one resource per
file at the top level. Give the inner directory containing the definitions.
A tarball, a Bundle and a parent directory containing only a nested
`package/` are unsuitable. A `package.json` with name and version identifies
the source in the generated comment and is optional.

1. Supply R4 constraint StructureDefinitions with unique canonical `url`s,
   `kind` of `resource` or `complex-type`, the constrained `type`,
   `derivation` of `constraint`, `baseDefinition` and a complete
   `snapshot.element` array. Include element ids, paths, types, cardinalities,
   target profiles, required bindings, constraints and slice definitions.
   Generate snapshots before compiling. A differential alone is refused.
   Do not reuse a shipped canonical. Supply other host definitions that
   the profiles depend on in the same invocation.
2. For a coded extension, include its own Extension profile with allowed
   `context`, fixed `Extension.url`, no nested extensions, and
   `Extension.value[x]` constrained to Coding with the required ValueSet
   canonical. On the resource, slice `extension` by value on `url`, using
   the extension profile under the slice's `type.profile`. Set the slice
   minimum to one when required. Send the complete `extension` array
   including URL and valueCoding, or provide the named slot alone.
   For example, `"extension:phase":{"valueCoding":{"system":"https://fhir.example.net/CodeSystem/phase","code":"review"}}`
   uses the URL fixed by the phase slice. Lift returns that object
   including its URL under `extension:phase` and any unrelated entries
   under `extension`. A missing required slice appears in `missing`.
   Inspect the compiled slots before mapping optional inputs. Use
   must-support only for actual support obligations.
3. Provide the terminology separately. A complete CodeSystem describes
   the local concepts. A ValueSet must name the allowed members. For a
   whole-system include, pass both JSON files to the table compiler with
   `CodeSystem.content` set to `complete`. Enumerated includes and
   enumerated excludes are supported. For filters or nested sets, supply
   a complete expansion, including every page, or use a provider. Keep
   codes and displays within the host's licence. A CodeSystem alone does
   not supply a binding table.

```sh
./scripts/gen-host-profiles.sh /path/to/package
cargo build -p fhir-pods-cli --features host-profiles
FEATURES=host-profiles ./scripts/build-wasm.sh
python3 tools/compile_valueset.py /path/to/package/CodeSystem-phase.json \
  /path/to/package/ValueSet-phase.json > terminology.txt
target/debug/fhir-pods lower "$HOST_PROFILE_URL" --terminology terminology.txt inputs.json
./scripts/gen-host-profiles.sh --reset
```

The reset restores the stub and shipped rule ids in source. Rebuild to
change the artifact. Keep the original definition bytes for checking
`sourceSha256`. A loaded table is definitive for its sets. An unknown
member fails a required binding. An absent table can leave a warning.
The table is a runtime input, including for the WASM build.

[The host fixture generator](../conformance/episode_host.py) builds all
thirteen profiles and one extension from the cached R4 snapshots, compiles
a synthetic code list and checks valid, unknown-code and missing-extension
cases. It builds in a private source copy so the test leaves an existing
host registry intact.

Run `python3 conformance/episode_host.py --wasm` with the validator cache,
Rust WASM target and Node available. It repeats the CLI verdicts through
the WASM pod with the same table, lifts and lowers the positive cases,
and checks the emitted files with the HL7 validator.
