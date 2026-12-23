//! The same inputs go through validator_cli in conformance/lowering.
use fhir_pods_core::{json, node::Node, wire, Validator};

const BASE: &str = "http://hl7.org/fhir/StructureDefinition/";

fn episode() -> Vec<(String, Node)> {
    let data = include_bytes!("../../../conformance/lowering/episode.json");
    let Node::Object(inputs) = Node::from_value(&json::parse(data).unwrap()) else { panic!() };
    assert_eq!(inputs.len(), 13);
    inputs
}

#[test]
fn episode_slots_round_trip_and_reject_unknown_status() {
    let v = Validator::new();
    for (ty, mut inputs) in episode() {
        let url = format!("{BASE}{ty}");
        let result = v.lower(&url, inputs.to_json().as_bytes()).unwrap();
        assert!(result.validation.is_valid(), "{ty}: {}", wire::report(&result.validation));
        let lift = v.lift("", result.resource.as_bytes()).unwrap();
        assert!(lift.validation.is_valid(), "{ty}: {}", wire::report(&lift.validation));
        assert!(lift.missing.is_empty() && lift.extras.is_empty() && lift.conflicts.is_empty(), "{lift:?}");
        let again = v.lower(&url, lift.inputs.as_bytes()).unwrap();
        // Pass-through keys like extension can move ahead of profile slots.
        let fields = |s: &str| {
            let Node::Object(pairs) = Node::from_value(&json::parse(s.as_bytes()).unwrap()) else { panic!() };
            pairs.into_iter().collect::<std::collections::BTreeMap<_, _>>()
        };
        assert!(again.validation.is_valid());
        assert_eq!(fields(&again.resource), fields(&result.resource), "{ty}");
        let status = if ty == "Goal" { "lifecycleStatus" } else { "status" };
        *inputs.member_mut(status).unwrap() = Node::Str("invalid-status".into());
        let bad = v.lower(&url, inputs.to_json().as_bytes()).unwrap();
        assert!(!bad.validation.is_valid());
        assert!(
            bad.validation
                .report
                .issues
                .iter()
                .any(|i| i.id == "binding.not-member" && i.path == format!("{ty}.{status}")),
            "{ty}"
        );
    }
}

#[test]
fn episode_links_check_their_owner_and_resolved_target() {
    let v = Validator::new();
    let (ty, mut inputs) = episode().into_iter().find(|(t, _)| t == "CarePlan").unwrap();
    let extension = inputs.member("extension").unwrap().to_json();
    let misplaced = format!(r#"{{"status":"active","extension":{extension}}}"#);
    let result = v.lower(&format!("{BASE}PlanDefinition"), misplaced.as_bytes()).unwrap();
    assert!(result.validation.report.issues.iter().any(|i| i.id == "extension.context"));
    let contained = inputs.to_json().replace("EpisodeOfCare/episode", "#episode");
    for (target, valid) in [
        (
            r#"{"resourceType":"EpisodeOfCare","id":"episode","status":"active","patient":{"reference":"Patient/p"}}"#,
            true,
        ),
        (r#"{"resourceType":"Patient","id":"episode"}"#, false),
    ] {
        inputs = Node::from_value(&json::parse(contained.as_bytes()).unwrap());
        inputs.member_or_insert(
            "contained",
            Node::Array(vec![Node::from_value(&json::parse(target.as_bytes()).unwrap())]),
        );
        let result = v.lower(&format!("{BASE}{ty}"), inputs.to_json().as_bytes()).unwrap();
        assert_eq!(result.validation.is_valid(), valid, "{}", wire::report(&result.validation));
        assert_eq!(result.validation.report.issues.iter().any(|i| i.id == "reference.target-type"), !valid);
    }
}

#[test]
fn episode_datatypes_evaluate_or_name_an_unavailable_conversion() {
    let v = Validator::new();
    for (ty, key, code) in
        [("Age", "age-1", "a"), ("Duration", "drt-1", "min"), ("Count", "cnt-3", "1"), ("Distance", "dis-1", "m")]
    {
        for (system, valid) in [("http://unitsofmeasure.org", true), ("https://example.org/units", false)] {
            let inputs = format!(
                r#"{{"status":"requested","intent":"order","input":[{{"type":{{"text":"Measure"}},"value{ty}":{{"value":1,"system":"{system}","code":"{code}"}}}}]}}"#
            );
            let r = v.lower(&format!("{BASE}Task"), inputs.as_bytes()).unwrap().validation;
            assert_eq!(r.is_valid(), valid, "{}", wire::report(&r));
            assert_eq!(r.report.issues.iter().any(|i| i.id == format!("inv.{key}")), !valid);
            assert!(!r.report.issues.iter().any(|i| i.id == "not-supported.fhirpath"));
        }
    }
    for (low, high, unit, expected) in [
        ("1.25", "1.250", "kg", None),
        ("-10", "-2.3", "kg", None),
        ("1.2500000000000001", "1.25", "kg", Some("inv.rng-2")),
        ("1", "1000", "g", Some("not-supported.fhirpath")),
    ] {
        let inputs = format!(
            r#"{{"lifecycleStatus":"active","description":"Recovery","subject":"Patient/p","target":[{{"measure":{{"text":"Mass"}},"detailRange":{{"low":{{"value":{low},"system":"http://unitsofmeasure.org","code":"kg"}},"high":{{"value":{high},"system":"http://unitsofmeasure.org","code":"{unit}"}}}}}}]}}"#
        );
        let r = v.lower(&format!("{BASE}Goal"), inputs.as_bytes()).unwrap().validation;
        assert_eq!(
            r.report.issues.iter().find(|i| matches!(i.id, "inv.rng-2" | "not-supported.fhirpath")).map(|i| i.id),
            expected,
            "{}",
            wire::report(&r)
        );
    }
}

#[test]
fn episode_specific_invariants_fire_on_declared_base_profiles() {
    let v = Validator::new();
    // Keep the exact R4 Consent expressions, including their literal system.
    let cases = [
        ("PlanDefinition", "pdf-0", r#"{"status":"active","name":"lowercase"}"#),
        ("ActivityDefinition", "adf-0", r#"{"status":"active","name":"lowercase"}"#),
        (
            "Task",
            "inv-1",
            r#"{"status":"requested","intent":"order","authoredOn":"2025-01-02","lastModified":"2025-01-01"}"#,
        ),
        (
            "CarePlan",
            "cpl-3",
            r#"{"status":"active","intent":"plan","subject":"Patient/p","activity":[{"reference":{"reference":"ServiceRequest/s"},"detail":{"status":"not-started"}}]}"#,
        ),
        (
            "CareTeam",
            "ctm-1",
            r##"{"contained":[{"resourceType":"Patient","id":"p"}],"participant":[{"member":{"reference":"#p"},"onBehalfOf":{"reference":"Organization/o"}}]}"##,
        ),
        ("Appointment", "app-1", r#"{"status":"proposed","participant":[{"status":"accepted"}]}"#),
        (
            "Appointment",
            "app-2",
            r#"{"status":"proposed","start":"2026-01-01T00:00:00Z","participant":[{"status":"accepted","actor":{"reference":"Patient/p"}}]}"#,
        ),
        (
            "Appointment",
            "app-3",
            r#"{"status":"booked","participant":[{"status":"accepted","actor":{"reference":"Patient/p"}}]}"#,
        ),
        (
            "Appointment",
            "app-4",
            r#"{"status":"proposed","cancelationReason":"Reason","participant":[{"status":"accepted","actor":{"reference":"Patient/p"}}]}"#,
        ),
        ("Consent", "ppc-1", r#"{"status":"active","scope":"Scope","category":["Category"]}"#),
        (
            "Goal",
            "gol-1",
            r#"{"lifecycleStatus":"active","description":"Goal","subject":"Patient/p","target":[{"detailString":"Detail"}]}"#,
        ),
        (
            "ServiceRequest",
            "prr-1",
            r#"{"status":"active","intent":"order","subject":"Patient/p","orderDetail":["Detail"]}"#,
        ),
    ];
    let assert_fires = |ty: &str, key: &str, inputs: &str| {
        let r = v.lower(&format!("{BASE}{ty}"), inputs.as_bytes()).unwrap().validation;
        assert!(
            !r.report.issues.iter().any(|i| i.id == "not-supported.fhirpath" || i.id == "lower.input"),
            "{key}: {}",
            wire::report(&r)
        );
        assert!(r.report.issues.iter().any(|i| i.id == format!("inv.{key}")), "{key}: {}", wire::report(&r));
    };
    for (ty, key, inputs) in cases {
        assert_fires(ty, key, inputs);
    }
    for (key, code) in [("ppc-2", "patient-privacy"), ("ppc-3", "research"), ("ppc-4", "adr"), ("ppc-5", "treatment")] {
        let inputs = format!(
            r#"{{"status":"active","scope":{{"coding":[{{"system":"something","code":"{code}"}}]}},"category":["Category"],"policyRule":"Rule"}}"#
        );
        assert_fires("Consent", key, &inputs);
    }
}

#[test]
fn workflow_extension_contexts_for_episode_resources() {
    let v = Validator::new();
    let link = r#"[{"url":"http://hl7.org/fhir/StructureDefinition/workflow-episodeOfCare","valueReference":{"reference":"EpisodeOfCare/episode"}}]"#;
    for (ty, mut inputs) in episode() {
        inputs.member_or_insert("extension", Node::from_value(&json::parse(link.as_bytes()).unwrap()));
        let r = v.lower(&format!("{BASE}{ty}"), inputs.to_json().as_bytes()).unwrap().validation;
        let allowed = matches!(
            ty.as_str(),
            "Appointment" | "CarePlan" | "Communication" | "Consent" | "Flag" | "Goal" | "ServiceRequest"
        );
        assert_eq!(r.is_valid(), allowed, "{ty}: {}", wire::report(&r));
        assert_eq!(r.report.issues.iter().any(|i| i.id == "extension.context"), !allowed);
    }
}

#[test]
fn required_host_extension_uses_the_existing_array_instance() {
    use fhir_pods_core::compiled::{CompiledProfile, Lowering};
    let base = fhir_pods_core::resource_profile(&format!("{BASE}EpisodeOfCare")).unwrap();
    let profile = CompiledProfile {
        url: "https://example.org/StructureDefinition/tracked-episode",
        lowering: Box::leak(Box::new(Lowering {
            fixed: &[("extension:phase.url", "https://example.org/phase")],
            slices: &[("extension:phase", 1)],
            slots: base.lowering.slots,
        })),
        ..*base
    };
    let inputs = json::parse(
        br#"{"status":"active","patient":"Patient/p","extension":[
       {"url":"https://example.org/other","valueBoolean":true},
       {"url":"https://example.org/phase","valueCode":"review"}]}"#,
    )
    .unwrap();
    let result = fhir_pods_core::lower::lower(&profile, &inputs, None).unwrap();
    let output = Node::from_value(&json::parse(result.resource.as_bytes()).unwrap());
    assert!(result.validation.is_valid(), "{:?}", result.validation);
    assert_eq!(output.member("extension"), Node::from_value(&inputs).member("extension"));
}

#[test]
fn uncoded_ranges_compare_like_units_and_require_numbers_on_present_bounds() {
    let v = Validator::new();
    for (low, high, expected) in [
        (r#"{"unit":"g","value":1}"#, r#"{"unit":"g","value":2}"#, None),
        (r#"{"unit":"g","value":2}"#, r#"{"unit":"g","value":1}"#, Some("inv.rng-2")),
        (r#"{"unit":"g"}"#, r#"{"unit":"g","value":2}"#, Some("inv.rng-2")),
        (r#"{"unit":"g","value":2}"#, r#"{"unit":"g"}"#, Some("inv.rng-2")),
        (r#"{"unit":"g","value":1}"#, r#"{"unit":"mg","value":2}"#, Some("not-supported.fhirpath")),
    ] {
        let inputs = format!(
            r#"{{"lifecycleStatus":"active","description":"Goal","subject":"Patient/p","target":[{{"measure":{{"text":"Mass"}},"detailRange":{{"low":{low},"high":{high}}}}}]}}"#
        );
        let result = v.lower(&format!("{BASE}Goal"), inputs.as_bytes()).unwrap();
        assert_eq!(
            result
                .validation
                .report
                .issues
                .iter()
                .find(|i| matches!(i.id, "inv.rng-2" | "not-supported.fhirpath"))
                .map(|i| i.id),
            expected
        );
    }
}
