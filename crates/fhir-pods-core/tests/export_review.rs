//! Independent T050 regression cases: compare content and identity coverage,
//! not just validation of the output.
use fhir_pods_core::export::ExportError;
use fhir_pods_core::node::Node;
use fhir_pods_core::{json, Validator};

const BASE: &str = "http://hl7.org/fhir/StructureDefinition/";
const AU_HR: &str = "http://hl7.org.au/fhir/core/StructureDefinition/au-core-heartrate";

fn parse(text: &str) -> Node {
    Node::from_value(&json::parse(text.as_bytes()).unwrap())
}
fn patient(v: &Validator) -> Node {
    parse(&v.lower(&format!("{BASE}Patient"), br#"{"id":"u1","identifier":[{"system":"https://example.org/mrn","value":"synthetic"}],"name":[{"family":"Example"}],"gender":"female","birthDate":"1988-04-12"}"#).unwrap().resource)
}
fn heart_rate(v: &Validator) -> Node {
    parse(&v.lower(&format!("{BASE}heartrate"), br#"{"id":"hr1","status":"final","subject":"Patient/u1","effectiveDateTime":"2026-09-20T08:00:00+10:00","valueQuantity.value":72}"#).unwrap().resource)
}
fn inputs(resources: &[Node]) -> Vec<u8> {
    Node::Object(vec![
        ("resources".into(), Node::Array(resources.to_vec())),
        ("document".into(), Node::Bool(false)),
        ("checkDocumentProfiles".into(), Node::Bool(true)),
    ])
    .to_json()
    .into_bytes()
}
fn put(node: &mut Node, key: &str, value: Node) {
    *node.member_or_insert(key, Node::Null) = value;
}

#[test]
fn quantity_qualifiers_extensions_and_fixed_primitive_carriers_are_preserved_or_named() {
    let v = Validator::new();
    let mut hr = heart_rate(&v);
    let quantity = hr.member_mut("valueQuantity").unwrap();
    put(quantity, "comparator", Node::Str("<".into()));
    put(
        quantity,
        "extension",
        parse(r#"[{"url":"https://example.org/precision","valueString":"synthetic-precision"}]"#),
    );
    put(
        quantity,
        "_code",
        parse(r#"{"extension":[{"url":"https://example.org/precision","valueString":"synthetic-carrier"}]}"#),
    );
    assert!(v.validate(hr.to_json().as_bytes()).is_valid());
    let lifted = v.lift(AU_HR, hr.to_json().as_bytes()).unwrap();
    for path in ["valueQuantity.comparator", "valueQuantity.extension", "valueQuantity._code"] {
        assert!(lifted.extras.iter().any(|p| p == path), "unextracted {path}: {:?}", lifted.extras);
    }
    for region in ["au", "us", "ips"] {
        let result = v.export(region, &inputs(&[patient(&v), hr.clone()])).unwrap();
        let output = &result.resources[1];
        let actual = parse(&output.resource);
        let Node::Object(expected) = hr.member("valueQuantity").unwrap() else { panic!() };
        let Node::Object(actual_quantity) = actual.member("valueQuantity").unwrap() else { panic!() };
        assert_eq!(actual_quantity.len(), expected.len());
        for (key, value) in expected {
            assert_eq!(actual.member("valueQuantity").unwrap().member(key), Some(value), "{region}: {key}");
        }
        assert!(output.validation.is_valid(), "{region}: {:?}", output.validation);
        assert!(output.extras.is_empty(), "{region}: {:?}", output.extras);
        for path in &lifted.extras {
            assert!(output.carried.contains(path), "{region}: {path} not reported as carried");
        }
    }
}

#[test]
fn an_uncovered_primitive_and_its_carrier_are_copied_once() {
    let v = Validator::new();
    let mut hr = heart_rate(&v);
    put(&mut hr, "issued", Node::Str("2026-09-20T08:01:00Z".into()));
    let carrier = parse(r#"{"extension":[{"url":"https://example.org/precision","valueString":"synthetic-issued"}]}"#);
    put(&mut hr, "_issued", carrier.clone());
    let result = v.export("au", &inputs(&[patient(&v), hr.clone()])).unwrap();
    let resource = &result.resources[1].resource;
    let actual = parse(resource);
    assert_eq!(actual.member("issued"), hr.member("issued"));
    assert_eq!(actual.member("_issued"), Some(&carrier));
    assert_eq!(resource.matches("\"_issued\":").count(), 1);
    assert!(result.resources[1].validation.is_valid());
}

#[test]
fn qualifiers_beneath_rebuilt_slices_are_never_silently_lost() {
    let v = Validator::new();
    let mut bp = parse(&v.lower(&format!("{BASE}bp"), br#"{"id":"bp1","status":"final","subject":"Patient/u1","effectiveDateTime":"2026-09-20T08:00:00+10:00","component:SystolicBP.valueQuantity.value":120,"component:DiastolicBP.valueQuantity.value":80}"#).unwrap().resource);
    let Node::Array(components) = bp.member_mut("component").unwrap() else { panic!() };
    put(components[0].member_mut("valueQuantity").unwrap(), "comparator", Node::Str("<".into()));
    assert!(v.validate(bp.to_json().as_bytes()).is_valid());
    for region in ["au", "us", "ips"] {
        let result = v.export(region, &inputs(&[patient(&v), bp.clone()])).unwrap();
        let output = &result.resources[1];
        assert!(
            output.extras.iter().any(|p| p == "component.valueQuantity.comparator"),
            "{region}: {:?}",
            output.extras
        );
        assert!(!output.carried.iter().any(|p| p.contains("comparator")));
    }
}

#[test]
fn a_conflicting_fixed_code_refuses_reprofiling_without_changing_the_measurement() {
    let v = Validator::new();
    let mut hr = heart_rate(&v);
    let quantity = hr.member_mut("valueQuantity").unwrap();
    put(quantity, "code", Node::Str("Hz".into()));
    put(quantity, "unit", Node::Str("Hz".into()));
    let lifted = v.lift(AU_HR, hr.to_json().as_bytes()).unwrap();
    assert!(lifted.conflicts.iter().any(|c| c.path == "valueQuantity.code" && c.given == "Hz" && c.fixed == "/min"));
    for region in ["au", "us", "ips"] {
        let result = v.export(region, &inputs(&[patient(&v), hr.clone()])).unwrap();
        let output = &result.resources[1];
        assert!(output.profile.is_none());
        assert_eq!(parse(&output.resource), hr);
        assert!(output.note.as_deref().unwrap().contains("not re-profiled"));
    }
}

#[test]
fn patient_references_distinguish_versions_foreign_ids_and_unresolved_authorities() {
    let v = Validator::new();
    for region in ["au", "us", "ips"] {
        for reference in ["Patient/u1", "Patient/u1/_history/7"] {
            let mut hr = heart_rate(&v);
            put(hr.member_mut("subject").unwrap(), "reference", Node::Str(reference.into()));
            let output = v.export(region, &inputs(&[patient(&v), hr])).unwrap();
            assert!(!output.resources[1].notes.iter().any(|n| n.contains("patient identity")), "{region}: {reference}");
        }
        for reference in [
            "Patient/OTHER",
            "Patient/OTHER/_history/7",
            "https://records.example/r4/Patient/OTHER",
            "https://records.example/r4/Patient/OTHER/_history/7",
        ] {
            let mut hr = heart_rate(&v);
            put(hr.member_mut("subject").unwrap(), "reference", Node::Str(reference.into()));
            assert_eq!(
                v.export(region, &inputs(&[patient(&v), hr])).unwrap_err(),
                ExportError::NotThisPatient(1, reference.into())
            );
        }
        for reference in [
            "https://records.example/r4/Patient/u1",
            "https://records.example/r4/Patient/u1/_history/7",
            "urn:uuid:aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
            "#local-patient",
        ] {
            let mut hr = heart_rate(&v);
            put(hr.member_mut("subject").unwrap(), "reference", Node::Str(reference.into()));
            let output = v.export(region, &inputs(&[patient(&v), hr.clone()])).unwrap();
            assert!(
                output.resources[1]
                    .notes
                    .iter()
                    .any(|n| n.contains("patient identity not established") && n.contains(reference)),
                "{region}: {reference}"
            );
            assert_eq!(parse(&output.resources[1].resource).member("subject"), hr.member("subject"));
        }
    }
}

#[test]
fn missing_record_identity_and_logical_references_have_explicit_coverage_notes() {
    let v = Validator::new();
    let hr = heart_rate(&v);
    let output = v.export("au", &inputs(std::slice::from_ref(&hr))).unwrap();
    assert!(output.resources[0].notes.iter().any(|n| n.contains("patient identity not established")));
    let mut p = patient(&v);
    let Node::Object(members) = &mut p else { panic!() };
    members.retain(|(k, _)| k != "id");
    let output = v.export("au", &inputs(&[p, hr.clone()])).unwrap();
    assert!(output.resources[1].notes.iter().any(|n| n.contains("patient identity not established")));
    let mut logical = hr;
    put(
        &mut logical,
        "subject",
        parse(r#"{"identifier":{"system":"https://example.org/patient-id","value":"synthetic"}}"#),
    );
    let output = v.export("au", &inputs(&[patient(&v), logical])).unwrap();
    assert!(output.resources[1].notes.iter().any(|n| n.contains("patient identity not established")));
}

#[test]
fn us_patient_demographics_survive_base_and_regional_slots() {
    let v = Validator::new();
    let profile = "http://hl7.org/fhir/us/core/StructureDefinition/us-core-patient";
    let inputs = br#"{
        "id":"p","identifier":[{"system":"https://example.org/records","value":"a"}],
        "active":false,"name":[{"family":"Example"}],"gender":"unknown","deceasedBoolean":false,
        "communication":[{"language":{"text":"English"}}],
        "extension":[
          {"url":"http://hl7.org/fhir/us/core/StructureDefinition/us-core-race",
           "extension":[{"url":"text","valueString":"Reported race"}]},
          {"url":"http://hl7.org/fhir/us/core/StructureDefinition/us-core-ethnicity",
           "extension":[{"url":"text","valueString":"Reported ethnicity"}]},
          {"url":"http://hl7.org/fhir/us/core/StructureDefinition/us-core-tribal-affiliation",
           "extension":[{"url":"tribalAffiliation","valueCodeableConcept":{"text":"Reported affiliation"}},
                        {"url":"isEnrolled","valueBoolean":false}]},
          {"url":"http://hl7.org/fhir/us/core/StructureDefinition/us-core-genderIdentity",
           "valueCodeableConcept":{"text":"Reported identity"}}
        ]}"#;
    let base = v.lower(&format!("{BASE}Patient"), inputs).unwrap();
    assert!(base.validation.is_valid(), "{:?}", base.validation);
    let lift = v.lift(profile, base.resource.as_bytes()).unwrap();
    assert!(lift.extras.is_empty() && lift.missing.is_empty(), "{lift:?}");
    let lowered = v.lower(profile, lift.inputs.as_bytes()).unwrap();
    assert!(lowered.validation.is_valid(), "{:?}", lowered.validation);
    let record = format!(r#"{{"resources":[{}],"document":false}}"#, base.resource);
    let exported = v.export("us", record.as_bytes()).unwrap();
    let patient = &exported.resources[0];
    assert!(patient.validation.is_valid() && patient.extras.is_empty());
    assert_eq!(patient.profile.unwrap().url, profile);
    let Node::Object(expected) = parse(std::str::from_utf8(inputs).unwrap()) else { panic!() };
    for result in [&lowered.resource, &patient.resource] {
        let actual = parse(result);
        for (key, value) in &expected {
            assert_eq!(actual.member(key), Some(value), "{key}");
        }
    }
    let invalid = lowered.resource.replace(r#""url":"text""#, r#""url":"other""#);
    let result = v.validate(invalid.as_bytes());
    assert!(!result.is_valid());
    assert!(result.report.issues.iter().any(|i| i.path.contains("extension:text")));
}

#[test]
fn us_patient_named_slices_and_unrelated_extensions_are_each_carried_once() {
    let v = Validator::new();
    let url = "http://hl7.org/fhir/us/core/StructureDefinition/us-core-patient";
    let input = r#"{"identifier":[{"system":"https://example.org/id","value":"a"}],
      "name":[{"family":"Example"}],"gender":"unknown",
      "extension":[{"url":"https://example.org/extra","valueString":"additional"}],
      "extension:genderIdentity":[{"valueCodeableConcept":{"text":"first"}},{"valueCodeableConcept":{"text":"second"}}],
      "extension:race":{"extension":[{"url":"text","valueString":"Reported race"}]}}"#;
    let result = v.lower(url, input.as_bytes()).unwrap();
    assert!(result.validation.is_valid(), "{:?}", result.validation);
    let lift = v.lift(url, result.resource.as_bytes()).unwrap();
    assert!(lift.extras.is_empty());
    let slots = parse(&lift.inputs);
    assert!(slots.member("extension:race").is_some());
    assert!(slots.member("extension:sex").is_none());
    assert!(slots.member("extension:birthsex").is_none());
    let again = v.lower(url, lift.inputs.as_bytes()).unwrap();
    assert!(again.validation.is_valid(), "{:?}", again.validation);
    // Lift can move a pass-through field ahead of named slots. Compare all
    // members, preserving the exact order and multiplicity of the extensions.
    let fields = |json: &str| {
        let Node::Object(mut fields) = parse(json) else { panic!() };
        fields.sort_by(|a, b| a.0.cmp(&b.0));
        fields
    };
    assert_eq!(fields(&result.resource), fields(&again.resource));
    let exported = v.export("us", &inputs(&[parse(&result.resource)])).unwrap();
    assert_eq!(parse(&exported.resources[0].resource).member("extension"), parse(&result.resource).member("extension"));
    let wrong = input.replace(
        r#""extension:race":{"extension""#,
        r#""extension:race":{"url":"https://example.org/extra","extension""#,
    );
    let bad = v.lower(url, wrong.as_bytes()).unwrap();
    assert!(!bad.validation.is_valid());
    assert_eq!(
        bad.validation.report.issues.iter().filter(|i| i.severity == fhir_pods_core::validate::Severity::Error).count(),
        1,
        "{:?}",
        bad.validation.report
    );
    let wrong_result = parse(&bad.resource);
    let Some(Node::Array(items)) = wrong_result.member("extension") else { panic!() };
    assert_eq!(items.len(), 4);
    assert!(bad.validation.report.issues.iter().any(|i| i.path == "extension:race" && i.message.contains("fixed")));
}

#[test]
fn fixed_codings_keep_supplied_labels_carriers_and_unclaimed_siblings() {
    let v = Validator::new();
    let mut hr = heart_rate(&v);
    let carrier = parse(r#"{"extension":[{"url":"https://example.org/translation","valueString":"local label"}]}"#);
    let Some(Node::Array(codes)) = hr.member_mut("code").unwrap().member_mut("coding") else { panic!() };
    put(&mut codes[0], "display", Node::Str("My own display".into()));
    put(&mut codes[0], "_display", carrier.clone());
    let Some(Node::Array(cats)) = hr.member_mut("category") else { panic!() };
    put(&mut cats[0], "text", Node::Str("Vitals (host)".into()));
    let Some(Node::Array(codes)) = cats[0].member_mut("coding") else { panic!() };
    put(&mut codes[0], "display", Node::Str("Host cat display".into()));
    cats.push(parse(r#"{"coding":[{"system":"urn:x","code":"a"}],"text":"Second"}"#));
    for url in [
        AU_HR,
        "http://hl7.org/fhir/us/core/StructureDefinition/us-core-heart-rate",
        "http://hl7.org/fhir/StructureDefinition/heartrate",
    ] {
        let mut declared = hr.clone();
        put(declared.member_mut("meta").unwrap(), "profile", Node::Array(vec![Node::Str(url.into())]));
        let lift = v.lift("", declared.to_json().as_bytes()).unwrap();
        assert_eq!(lift.extras, ["category[1]"], "{url}: {}", lift.inputs);
        let again = v.lower(url, lift.inputs.as_bytes()).unwrap();
        for label in ["My own display", "local label", "Host cat display", "Vitals (host)"] {
            assert!(again.resource.contains(label), "{url}: {}", again.resource);
        }
    }
    for region in ["us", "au", "nz", "ips", "ca", "uk"] {
        for check in [true, false] {
            let record =
                format!(r#"{{"resources":[{}],"document":false,"checkDocumentProfiles":{check}}}"#, hr.to_json());
            let result = v.export(region, record.as_bytes()).unwrap();
            let output = &result.resources[0];
            assert!(output.extras.is_empty(), "{region}: {:?}", output.extras);
            for label in ["My own display", "local label", "Host cat display", "Vitals (host)", "Second"] {
                assert_eq!(output.resource.matches(label).count(), 1, "{region}: {}", output.resource);
            }
            let out = parse(&output.resource);
            let Some(Node::Array(codings)) = out.member("code").unwrap().member("coding") else { panic!() };
            let hr_coding = codings.iter().find(|c| c.member("code").and_then(Node::as_str) == Some("8867-4")).unwrap();
            assert_eq!(hr_coding.member("_display"), Some(&carrier));
        }
    }
}

#[test]
fn component_text_and_local_codings_stay_with_their_slice_when_reordered() {
    let v = Validator::new();
    let mut bp=parse(&v.lower(&format!("{BASE}bp"),br#"{"status":"final","subject":"Patient/u1","effectiveDateTime":"2026-09-20T08:00:00Z","component:SystolicBP.valueQuantity.value":120,"component:DiastolicBP.valueQuantity.value":78}"#).unwrap().resource);
    let Some(Node::Array(items)) = bp.member_mut("component") else { panic!() };
    items.reverse();
    for item in items {
        let concept = item.member_mut("code").unwrap();
        let Some(Node::Array(codings)) = concept.member_mut("coding") else { panic!() };
        let id = codings[0].member("code").unwrap().as_str().unwrap().to_owned();
        codings.insert(
            0,
            parse(&format!(r#"{{"system":"https://example.org/local","code":"L{id}","display":"Local {id}"}}"#)),
        );
        put(concept, "text", Node::Str(format!("Host {id}")));
    }
    let mut duplicate = bp.clone();
    let Some(Node::Array(parts)) = duplicate.member_mut("component") else { panic!() };
    let mut repeated = parts[0].clone();
    put(repeated.member_mut("code").unwrap(), "text", Node::Str("Ambiguous".into()));
    parts.push(repeated);
    let url = "http://hl7.org/fhir/us/core/StructureDefinition/us-core-blood-pressure";
    let dup = v.lift(url, duplicate.to_json().as_bytes()).unwrap();
    assert!(dup.extras.contains(&"component[2]".to_string()), "{dup:?}");
    assert!(!dup.inputs.contains("Ambiguous"));
    for region in ["us", "au", "ips"] {
        let result = v.export(region, &inputs(std::slice::from_ref(&bp))).unwrap();
        let output = &result.resources[0];
        let profile = output.profile.unwrap();
        let lift = v.lift(profile.url, bp.to_json().as_bytes()).unwrap();
        let again = v.lower(profile.url, lift.inputs.as_bytes()).unwrap();
        assert!(lift.extras.is_empty() && output.extras.is_empty(), "{region}: {lift:?}");
        for s in [&output.resource, &again.resource] {
            let actual = parse(s);
            let Some(Node::Array(parts)) = actual.member("component") else { panic!() };
            assert_eq!(parts.len(), 2);
            for part in parts {
                let concept = part.member("code").unwrap();
                let Some(Node::Array(codings)) = concept.member("coding") else { panic!() };
                let id = codings
                    .iter()
                    .find(|c| c.member("system").and_then(Node::as_str) == Some("http://loinc.org"))
                    .unwrap()
                    .member("code")
                    .unwrap()
                    .as_str()
                    .unwrap();
                assert_eq!(concept.member("text"), Some(&Node::Str(format!("Host {id}"))));
                assert!(codings.iter().any(|c| c.member("display") == Some(&Node::Str(format!("Local {id}")))));
            }
        }
    }
}

#[test]
fn coverage_type_text_and_non_us_extension_round_trip_once() {
    let v = Validator::new();
    let coverage = r#"{"resourceType":"Coverage","status":"active","beneficiary":{"reference":"Patient/u1"},"payor":[{"reference":"Organization/o"}],"class":[{"type":{"coding":[{"system":"http://terminology.hl7.org/CodeSystem/coverage-class","code":"group"}],"text":"Host group"},"value":"1"}]}"#;
    let url = "http://hl7.org/fhir/us/core/StructureDefinition/us-core-coverage";
    let lifted = v.lift(url, coverage.as_bytes()).unwrap();
    let again = v.lower(url, lifted.inputs.as_bytes()).unwrap();
    let exported = v.export("us", &inputs(&[parse(coverage)])).unwrap();
    for output in [&again.resource, &exported.resources[0].resource] {
        assert_eq!(output.matches("Host group").count(), 1, "{output}");
    }
    let mut p = patient(&v);
    put(&mut p, "extension", parse(r#"[{"url":"https://example.org/local","valueString":"once"}]"#));
    let au = "http://hl7.org.au/fhir/core/StructureDefinition/au-core-patient";
    let lift = v.lift(au, p.to_json().as_bytes()).unwrap();
    assert!(!lift.extras.iter().any(|x| x.starts_with("extension")));
    let output = v.export("au", &inputs(&[p.clone()])).unwrap();
    assert_eq!(parse(&output.resources[0].resource).member("extension"), p.member("extension"));
}

#[test]
fn primitive_extension_only_input_does_not_create_a_second_logical_field() {
    let v = Validator::new();
    let p = parse(
        r#"{"resourceType":"Patient","identifier":[{"system":"https://example.org/id","value":"1"}],"name":[{"family":"Example"}],"gender":"unknown","_birthDate":{"extension":[{"url":"http://hl7.org/fhir/StructureDefinition/data-absent-reason","valueCode":"unknown"}]}}"#,
    );
    let au = "http://hl7.org.au/fhir/core/StructureDefinition/au-core-patient";
    let lifted = v.lift(au, p.to_json().as_bytes()).unwrap();
    assert!(lifted.extras.is_empty(), "{:?}", lifted.extras);
    let export = v.export("au", &inputs(std::slice::from_ref(&p))).unwrap();
    let item = &export.resources[0];
    assert!(item.validation.is_valid(), "{:?}", item.validation);
    assert!(item.extras.is_empty());
    let out = parse(&item.resource);
    assert!(out.member("birthDate").is_none());
    assert_eq!(out.member("_birthDate"), p.member("_birthDate"));
}

#[test]
fn export_does_not_reinterpret_malformed_fhir_as_slot_shorthand() {
    let v = Validator::new();
    for region in ["us", "au", "ips", "uk", "ca", "nz"] {
        for (fields, rule, count) in [
            (
                r#""active":"yes","managingOrganization":"Organization/x","deceasedBoolean":"no","maritalStatus":"M","multipleBirthInteger":"2""#,
                "structure.json-type",
                5,
            ),
            (r#""birthDate":"not-a-date""#, "value.invalid", 1),
            (r#""managingOrganization":"Organization/x""#, "structure.json-type", 1),
        ] {
            let given = format!(
                r#"{{"resourceType":"Patient","identifier":[{{"system":"https://example.org/mrn","value":"1"}}],"name":[{{"family":"Example"}}],"gender":"female",{fields}}}"#
            );
            let input = format!(r#"{{"resources":[{given}],"document":false}}"#);
            let result = v.export(region, input.as_bytes()).unwrap();
            let r = &result.resources[0];
            assert_eq!(parse(&r.resource), parse(&given), "{region}");
            assert!(!r.validation.is_valid());
            assert_eq!(
                r.validation.report.issues.iter().filter(|i| i.id == rule).count(),
                count,
                "{region}: {:?}",
                r.validation
            );
        }
    }
}

#[test]
fn whole_extension_input_rejects_wrong_json_without_an_empty_extension() {
    let v = Validator::new();
    let url = "http://hl7.org/fhir/us/core/StructureDefinition/us-core-patient";
    for bad in [r#""x""#, "5", "null", r#"["x"]"#] {
        let inputs = format!(
            r#"{{"identifier":[{{"system":"https://example.org/id","value":"a"}}],"name":[{{"family":"Example"}}],"gender":"unknown","extension:birthsex":{bad}}}"#
        );
        let result = v.lower(url, inputs.as_bytes()).unwrap();
        assert!(parse(&result.resource).member("extension").is_none(), "{}", result.resource);
        let errors: Vec<_> = result
            .validation
            .report
            .issues
            .iter()
            .filter(|i| i.path.contains("extension") || i.id == "inv.ext-1")
            .collect();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].id, "lower.input");
    }
}

#[test]
fn required_whole_extension_counts_matching_items_only() {
    use fhir_pods_core::compiled::{CompiledProfile, Lowering, Max, Slot};
    let base = fhir_pods_core::resource_profile(&format!("{BASE}Patient")).unwrap();
    let p = Box::leak(Box::new(CompiledProfile {
        lowering: Box::leak(Box::new(Lowering {
            fixed: &[("extension:report.url", "https://example.org/report")],
            slices: &[("extension:report", 1)],
            slots: &[Slot {
                path: "extension:report",
                ty: "Extension",
                min: 1,
                max: Max::Bounded(1),
                choices: &[],
                must_support: true,
            }],
        })),
        ..*base
    }));
    let v = Validator::new();
    for (url, missing) in [("other", true), ("report", false)] {
        let src = format!(
            r#"{{"resourceType":"Patient","extension":[{{"url":"https://example.org/{url}","valueBoolean":true}}]}}"#
        );
        let l = fhir_pods_core::lift::lift(p, src.as_bytes(), &v).unwrap();
        assert_eq!(l.missing.contains(&"extension:report"), missing);
        let r = fhir_pods_core::lower::lower(p, &json::parse(l.inputs.as_bytes()).unwrap(), None).unwrap();
        assert_eq!(parse(&r.resource).member("extension"), parse(&src).member("extension"));
    }
}

#[test]
fn au_whole_extension_and_optional_patient_slots_round_trip() {
    let url = "http://hl7.org.au/fhir/core/StructureDefinition/au-core-patient";
    let v = Validator::new();
    let r = v
        .lower(
            url,
            br#"{"extension:mothersMaidenName":{"valueString":"Example"},"active":true,"multipleBirthInteger":2}"#,
        )
        .unwrap();
    assert!(!r.validation.report.issues.iter().any(|i| i.id == "lower.input"), "{:?}", r.validation);
    assert!(r.resource.contains("patient-mothersMaidenName"));
    let l = v.lift(url, r.resource.as_bytes()).unwrap();
    let slots = parse(&l.inputs);
    for key in ["active", "extension:mothersMaidenName", "multipleBirthInteger"] {
        assert!(slots.member(key).is_some(), "{key}: {}", l.inputs);
    }
    assert_eq!(parse(&v.lower(url, l.inputs.as_bytes()).unwrap().resource), parse(&r.resource));
}

#[test]
fn optional_identifier_slice_keeps_the_official_identifier_and_all_repetitions() {
    let url = "http://hl7.org.nz/fhir/StructureDefinition/NzPatient";
    let v = Validator::new();
    for count in [1, 3] {
        let ids = (0..count)
            .map(|i| {
                format!(
                    r#"{{"use":"{}","system":"https://standards.digital.health.nz/ns/nhi-id","value":"example-{i}"}}"#,
                    if i == 0 { "official" } else { "old" }
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let src = format!(r#"{{"resourceType":"Patient","identifier":[{ids}]}}"#);
        let l = v.lift(url, src.as_bytes()).unwrap();
        let r = v.lower(url, l.inputs.as_bytes()).unwrap();
        let ex = v.export("nz", format!(r#"{{"resources":[{src}],"document":false}}"#).as_bytes()).unwrap();
        for out in [&r.resource, &ex.resources[0].resource] {
            assert_eq!(parse(out).member("identifier"), parse(&src).member("identifier"));
        }
    }
}

#[test]
fn optional_fixed_coding_survives_lift_and_document_profile_checks() {
    let url = "http://hl7.org.au/fhir/core/StructureDefinition/au-core-smokingstatus";
    let v = Validator::new();
    let src = format!(
        r#"{{"resourceType":"Observation","meta":{{"profile":["{url}"]}},
      "status":"final","subject":{{"reference":"Patient/p"}},"effectiveDateTime":"2020-01-01",
      "category":[{{"coding":[{{"system":"http://terminology.hl7.org/CodeSystem/observation-category","code":"social-history"}}]}}],
      "code":{{"coding":[{{"system":"http://snomed.info/sct","code":"1747861000168109"}},{{"system":"http://loinc.org","code":"72166-2"}}]}},
      "valueCodeableConcept":{{"coding":[{{"system":"http://snomed.info/sct","code":"77176002"}}]}}}}"#
    );
    let l = v.lift(url, src.as_bytes()).unwrap();
    let r = v.lower(url, l.inputs.as_bytes()).unwrap();
    assert_eq!(r.resource.matches("72166-2").count(), 1);
    for check in [false, true] {
        let e = v
            .export(
                "au",
                format!(r#"{{"resources":[{src}],"document":false,"checkDocumentProfiles":{check}}}"#).as_bytes(),
            )
            .unwrap();
        let x = &e.resources[0];
        assert_eq!(x.profile.unwrap().url, url);
        assert_eq!(x.also.is_some(), check);
        assert!(x.validation.is_valid(), "{:?}", x.validation);
        assert_eq!(x.resource.matches("72166-2").count(), 1);
    }
}

#[test]
fn a_deferred_slice_cannot_claim_or_hide_an_extra_lab_category() {
    let url = "http://hl7.org.au/fhir/core/StructureDefinition/au-core-diagnosticresult-path";
    let src = format!(
        r#"{{"resourceType":"Observation","meta":{{"profile":["{url}"]}},
      "status":"final","code":{{"coding":[{{"system":"http://loinc.org","code":"14646-4"}}]}},
      "category":[{{"coding":[{{"system":"http://terminology.hl7.org/CodeSystem/observation-category","code":"laboratory"}}]}},
      {{"coding":[{{"system":"http://terminology.hl7.org/CodeSystem/v2-0074","code":"CH"}}],"text":"Chemistry"}}]}}"#
    );
    let v = Validator::new();
    let l = v.lift(url, src.as_bytes()).unwrap();
    assert_eq!(l.extras, ["category[1]"]);
    let e = v.export("au", format!(r#"{{"resources":[{src}],"document":false}}"#).as_bytes()).unwrap();
    let x = &e.resources[0];
    assert_eq!(x.profile.unwrap().url, url);
    assert_eq!(x.carried, ["category[1]"]);
    assert!(x.extras.is_empty());
    let a = parse(&x.resource);
    let b = parse(&src);
    let (Some(Node::Array(actual)), Some(Node::Array(expected))) = (a.member("category"), b.member("category")) else {
        panic!()
    };
    assert_eq!(actual.len(), 2);
    assert_eq!(actual[1], expected[1]);
}

#[test]
fn fixed_direct_codings_retain_labels_on_the_matching_audit_entity() {
    let v = Validator::new();
    let url = "https://profiles.ihe.net/ITI/BALP/StructureDefinition/IHE.BasicAudit.PatientCreate";
    let a=v.audit("patient-create",br#"{"recorded":"2026-09-16T10:00:00Z","client":{"who":"Device/app-7","network":"10.0.0.7"},"server":{"who":{"display":"fhir.example.org"},"network":"https://fhir.example.org/r4"},"source":{"observer":"Device/audit"},"data":"Observation/hr1","patient":"Patient/p1"}"#).unwrap();
    let mut src = parse(&a.resource);
    put(src.member_mut("type").unwrap(), "display", Node::Str("Host type".into()));
    let Some(Node::Array(sub)) = src.member_mut("subtype") else { panic!() };
    put(&mut sub[0], "display", Node::Str("Host subtype".into()));
    let Some(Node::Array(entities)) = src.member_mut("entity") else { panic!() };
    for x in entities {
        let reference = x.member("what").unwrap().member("reference").unwrap().as_str().unwrap().to_owned();
        put(x.member_mut("type").unwrap(), "display", Node::Str(reference.clone()));
        if reference == "Patient/p1" {
            put(x.member_mut("role").unwrap(), "display", Node::Str("Host role".into()));
        }
    }
    let l = v.lift(url, src.to_json().as_bytes()).unwrap();
    assert!(l.extras.is_empty(), "{l:?}");
    let r = v.lower(url, l.inputs.as_bytes()).unwrap();
    assert!(r.validation.is_valid(), "{:?}", r.validation);
    let out = parse(&r.resource);
    for key in ["type", "subtype"] {
        assert_eq!(out.member(key), src.member(key), "{key}");
    }
    // Slice order can change. Check that each display follows its entity.
    let Some(Node::Array(actual)) = out.member("entity") else { panic!() };
    let Some(Node::Array(expected)) = src.member("entity") else { panic!() };
    assert_eq!(actual.len(), expected.len());
    for entity in expected {
        assert!(actual.contains(entity), "{entity:?} absent from {actual:?}");
    }
}

#[test]
fn missing_required_pattern_gets_its_own_coding_beside_the_supplied_slice() {
    let v = Validator::new();
    let url = "http://hl7.org.au/fhir/ps/StructureDefinition/au-ps-smokingstatus";
    let src = r#"{"resourceType":"Observation","status":"final",
      "subject":{"reference":"Patient/p"},"effectiveDateTime":"2020-01-01",
      "category":[{"coding":[{"system":"http://terminology.hl7.org/CodeSystem/observation-category","code":"social-history"}]}],
      "code":{"coding":[{"system":"http://loinc.org","code":"72166-2","display":"Host label"}]},
      "valueCodeableConcept":{"coding":[{"system":"http://snomed.info/sct","code":"77176002"}]}}"#;
    let l = v.lift(url, src.as_bytes()).unwrap();
    let r = v.lower(url, l.inputs.as_bytes()).unwrap();
    let e = v.export("au", format!(r#"{{"resources":[{src}],"document":false}}"#).as_bytes()).unwrap();
    let x = &e.resources[0];
    assert_eq!(x.profile.unwrap().url, url);
    for (out, verdict) in [(&r.resource, &r.validation), (&x.resource, &x.validation)] {
        assert!(verdict.is_valid(), "{verdict:?}");
        assert_eq!(out.matches("1747861000168109").count(), 1);
        assert_eq!(out.matches("72166-2").count(), 1);
        let result = parse(out);
        let Some(Node::Array(items)) = result.member("code").unwrap().member("coding") else { panic!() };
        assert_eq!(items.len(), 2);
        assert!(items.iter().any(|item| item.member("code").and_then(Node::as_str) == Some("72166-2")
            && item.member("display").and_then(Node::as_str) == Some("Host label")));
    }
}

#[test]
fn unlabelled_repeating_coding_claims_only_the_pattern_instance() {
    let v = Validator::new();
    let url = "https://profiles.ihe.net/ITI/BALP/StructureDefinition/IHE.IUA.71";
    let src = br#"{"resourceType":"AuditEvent","subtype":[
        {"system":"https://example.org/events","code":"local","display":"Other"},
        {"system":"urn:ihe:event-type-code","code":"ITI-71","display":"Host label"}]}"#;
    let l = v.lift(url, src).unwrap();
    assert_eq!(l.extras, ["subtype[0]"]);
    let r = v.lower(url, l.inputs.as_bytes()).unwrap();
    assert!(!r.validation.report.issues.iter().any(|i| i.id == "lower.input"));
    let out = parse(&r.resource);
    let Some(Node::Array(items)) = out.member("subtype") else { panic!() };
    assert_eq!(items, &[parse(r#"{"system":"urn:ihe:event-type-code","code":"ITI-71","display":"Host label"}"#)]);
}

const UK: &str = "https://fhir.hl7.org.uk/StructureDefinition/UKCore-";

#[test]
fn uk_patient_accepts_child_inputs_but_lifts_each_extension_only_once() {
    let v = Validator::new();
    let url = format!("{UK}Patient");
    let profile = fhir_pods_core::resource_profile(&url).unwrap();
    for key in ["extension:birthPlace", "extension:birthPlace.valueAddress"] {
        assert!(profile.lowering.slots.iter().any(|s| s.path == key));
    }
    let r = v
        .lower(&url, br#"{"name":[{"family":"Example"}],"extension:birthPlace.valueAddress":{"city":"Leeds"}}"#)
        .unwrap();
    assert!(r.validation.is_valid(), "{:?}", r.validation);
    let expected = parse(
        r#"[{"valueAddress":{"city":"Leeds"},"url":"http://hl7.org/fhir/StructureDefinition/patient-birthPlace"}]"#,
    );
    assert_eq!(parse(&r.resource).member("extension"), Some(&expected));
    let l = v.lift(&url, r.resource.as_bytes()).unwrap();
    let inputs = parse(&l.inputs);
    assert!(inputs.member("extension:birthPlace").is_some());
    assert!(inputs.member("extension:birthPlace.valueAddress").is_none());
    assert!(l.extras.is_empty() && l.missing.is_empty(), "{l:?}");
    let again = v.lower(&url, l.inputs.as_bytes()).unwrap();
    assert!(again.validation.is_valid());
    assert_eq!(parse(&again.resource).member("extension"), Some(&expected));
}

#[test]
fn uk_mixed_child_and_whole_extension_forms_are_rejected_without_duplication() {
    let v = Validator::new();
    for keys in [
        r#""extension:birthPlace":{"valueAddress":{"city":"Leeds"}},"extension:birthPlace.valueAddress":{"city":"York"}"#,
        r#""extension:birthPlace.valueAddress":{"city":"York"},"extension:birthPlace":{"valueAddress":{"city":"Leeds"}}"#,
    ] {
        let r = v.lower(&format!("{UK}Patient"), format!("{{{keys}}}").as_bytes()).unwrap();
        assert!(!r.validation.is_valid());
        assert_eq!(r.validation.report.issues.iter().filter(|i| i.id == "lower.input").count(), 1);
        assert_eq!(r.resource.matches("patient-birthPlace").count(), 1);
        assert!(r.resource.contains("Leeds"));
    }
}

#[test]
fn uk_nested_extensions_round_trip_through_whole_slots_without_rebuilding_children() {
    let v = Validator::new();
    for (kind, slice, fields, subfields) in [
        (
            "FamilyMemberHistory",
            "participantR5",
            r#""status":"completed","patient":{"reference":"Patient/p"},"relationship":{"text":"Parent"}"#,
            r#""extension:participantR5.extension:actor.valueReference":"Practitioner/a""#,
        ),
        (
            "Observation",
            "triggeredByR5",
            r#""status":"final","subject":{"reference":"Patient/p"},"code":{"text":"Result"}"#,
            r#""extension:triggeredByR5.extension:observation.valueReference":"Observation/a","extension:triggeredByR5.extension:type.valueCode":"reflex""#,
        ),
    ] {
        let url = format!("{UK}{kind}");
        let r = v.lower(&url, format!("{{{fields},{subfields}}}").as_bytes()).unwrap();
        assert!(r.validation.is_valid(), "{kind}: {} {:?}", r.resource, r.validation);
        let l = v.lift(&url, r.resource.as_bytes()).unwrap();
        let key = format!("extension:{slice}");
        assert!(parse(&l.inputs).member(&key).is_some());
        assert!(!l.inputs.contains(&format!("{key}.")));
        assert!(l.missing.is_empty() && l.extras.is_empty(), "{l:?}");
        let again = v.lower(&url, l.inputs.as_bytes()).unwrap();
        let e = v.export("uk", format!(r#"{{"document":false,"resources":[{}]}}"#, r.resource).as_bytes()).unwrap();
        let x = &e.resources[0];
        assert_eq!(x.profile.unwrap().url, url);
        assert!(x.missing.is_empty() && x.extras.is_empty());
        assert!(again.validation.is_valid() && x.validation.is_valid());
        for out in [&again.resource, &x.resource] {
            assert_eq!(parse(out).member("extension"), parse(&r.resource).member("extension"));
        }
    }
}

#[test]
fn uk_whole_extension_still_validates_required_children() {
    let v = Validator::new();
    let url = format!("{UK}FamilyMemberHistory");
    let r = v
        .lower(
            &url,
            br#"{"status":"completed","patient":"Patient/p","relationship":"Parent",
      "extension:participantR5":[{"extension":[{"url":"function","valueCodeableConcept":{"text":"Participant"}}]}]}"#,
        )
        .unwrap();
    assert!(!r.validation.is_valid());
    assert!(!r.resource.contains(r#""url":"actor""#));
    let l = v.lift(&url, r.resource.as_bytes()).unwrap();
    assert!(l
        .validation
        .report
        .issues
        .iter()
        .any(|i| i.id == "structure.required" && i.path.ends_with("extension:actor")));
    assert!(!l.missing.iter().any(|p| p.starts_with("extension:participantR5.")));
}
