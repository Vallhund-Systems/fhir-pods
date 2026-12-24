//! Lifting — read a resource back into the profile's *variable* data: the
//! reverse of lowering.
//!
//! A compiled profile fixes most of a resource; the rest is its slots. Lift
//! reads the value at every slot out of a resource — the same slot vocabulary
//! lowering takes — so a host's map from FHIR to its own model is a map from
//! slot paths to fields, and nothing else. What the profile fixes is not
//! lifted (it is the profile's, not the record's); what no slot, fixed leaf
//! or pass-through member covers is listed in `extras`, so nothing in the
//! record is silently left behind; a required slot the record lacks is
//! listed in `missing`. The resource is validated against the profile on the
//! way in — a lifted record is never trusted unverified — and the verdict
//! comes back with the inputs.
//!
//! `lower(lift(r))` is a resource that validates like `r` did: the
//! conformance harness holds every corpus example to that.
use alloc::collections::BTreeSet;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::compiled::{CompiledProfile, Discriminator, Max, Slice};
use crate::document::{Document, Parsed, TreeDoc};
use crate::json::Value;
use crate::node::Node;
use crate::terminology::TerminologyProvider;
use crate::{typing, Validation, Validator};

/// The outcome: the inputs (a JSON object keyed by slot path, as lowering
/// takes them), the resource's validation against the profile, the required
/// slots it lacked, and the element paths no slot covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lifted {
    pub inputs: String,
    pub validation: Validation,
    /// Required slots (`min >= 1`) the resource has no value for.
    pub missing: Vec<&'static str>,
    /// Element paths present in the resource that no slot, fixed leaf or
    /// pass-through member covers — not lifted, named. An item of a
    /// repeating element that no slice claims and no slot takes is named
    /// with its index (`component[2]`, `code.coding[1]`).
    pub extras: Vec<String>,
    /// Values the resource carries at leaves the profile fixes, that
    /// disagree with the fixed value: the record is not this profile's
    /// kind as it stands (a blood pressure in kPa under a profile that
    /// fixes mm[Hg]) — lowering the inputs would replace the value, so a
    /// caller re-profiling must not.
    pub conflicts: Vec<Conflict>,
}

impl Lifted {
    /// Shared result shape for the C ABI and CLI, including fixed-value conflicts.
    pub fn to_json(&self) -> String {
        let missing = Node::Array(self.missing.iter().map(|p| Node::Str((*p).into())).collect());
        let extras = Node::Array(self.extras.iter().cloned().map(Node::Str).collect());
        let conflicts = Node::Array(
            self.conflicts
                .iter()
                .map(|c| {
                    Node::Object(alloc::vec![
                        ("path".into(), Node::Str(c.path.into())),
                        ("given".into(), Node::Str(c.given.clone())),
                        ("fixed".into(), Node::Str(c.fixed.into())),
                    ])
                })
                .collect(),
        );
        alloc::format!(
            "{{\"inputs\":{},\"validation\":{},\"missing\":{},\"extras\":{},\"conflicts\":{}}}",
            self.inputs,
            crate::wire::report(&self.validation),
            missing.to_json(),
            extras.to_json(),
            conflicts.to_json()
        )
    }
}

/// A record value that disagrees with what the profile fixes there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    /// The labelled path of the fixed leaf.
    pub path: &'static str,
    /// What the record carries there, as text.
    pub given: String,
    /// What the profile fixes.
    pub fixed: &'static str,
}

/// Why lifting could not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiftError {
    /// No compiled profile with that canonical URL.
    UnknownProfile,
    /// No URL given and the resource declares no compiled profile.
    NoProfileDeclared,
    /// The input is not a FHIR resource (a JSON object with a `resourceType`).
    NotAResource,
    /// The profile is for another resource type.
    WrongResourceType,
}

impl core::fmt::Display for LiftError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            LiftError::UnknownProfile => "no compiled profile with that URL",
            LiftError::NoProfileDeclared => "no profile given and the resource declares none the registry has compiled",
            LiftError::NotAResource => "input is not a FHIR resource",
            LiftError::WrongResourceType => "the profile is for another resource type",
        })
    }
}

impl core::error::Error for LiftError {}

/// Members any resource may carry that no slot lists: lifted as given.
const PASS_THROUGH: &[&str] =
    &["id", "text", "contained", "extension", "modifierExtension", "language", "implicitRules"];

/// Members that are the profile's or the wire's, never the record's.
/// `meta.profile` is the profile's; the rest of `meta` (security labels,
/// tags, source, version) is the record's and is lifted under `meta`.
const NOT_DATA: &[&str] = &["resourceType", "meta"];

/// Does the base spec make `element` (unlabelled, resource-relative) an array?
fn is_repeating(resource_type: &'static str, element: &str) -> bool {
    let mut ctx = Some(resource_type);
    let segs: Vec<&str> = element.split('.').collect();
    for (i, seg) in segs.iter().enumerate() {
        let Some(c) = ctx else { return false };
        if i + 1 == segs.len() {
            return typing::repeats(c, seg);
        }
        // Primitive extensions live under the separate _field carrier.
        // Walking the logical field's extension slices as JSON arrays
        // would create a second, invalid field when only _field exists.
        let Some(child) = typing::child(c, seg) else { return false };
        if crate::document::is_primitive(child.ty) {
            return false;
        }
        ctx = Some(child.ctx);
    }
    false
}

/// The compiled slice for `element` (unlabelled, resource-relative) named `label`.
fn find_slice<'p>(profile: &'p CompiledProfile, element: &str, label: &str) -> Option<&'p Slice> {
    let full = alloc::format!("{}.{}", profile.resource_type, element);
    profile.slicings.iter().find(|s| s.path == full).and_then(|s| s.slices.iter().find(|sl| sl.name == label))
}

/// Does an instance belong to the slice, by the profile's own discriminators?
/// A `Member` discriminator the provider cannot decide is not a claim.
fn in_slice(slice: &Slice, inst: &TreeDoc<'_, '_>, tx: &dyn TerminologyProvider) -> bool {
    slice.discriminators.iter().all(|d| match d {
        Discriminator::Member { path, binding } => {
            matches!(crate::engine::membership_at(binding, inst, path, tx), crate::terminology::Membership::Member)
        }
        Discriminator::Value { path, value } => inst.scalars(path).contains(value),
        Discriminator::Pattern { path, pairs } => inst.instances(path).iter().any(|n| {
            pairs.iter().all(|(rel, v)| {
                let p = if rel.is_empty() { "$this".to_string() } else { alloc::format!("$this.{rel}") };
                n.scalars(&p).contains(v)
            })
        }),
        Discriminator::Type { .. } => true,
        Discriminator::ResourceType { path, ty } => {
            inst.instances(path).iter().any(|r| r.scalars("$this.resourceType") == [*ty])
        }
        // a Bundle entry or a section entry discriminated by profile or by
        // what a reference resolves to: documents are assembled, not lifted
        Discriminator::Profile { .. } | Discriminator::ResolvedType { .. } | Discriminator::ResolvedProfile { .. } => {
            false
        }
    })
}

/// The value at a labelled slot path inside the resource. A labelled
/// segment (`component:SystolicBP`) selects the array element the profile's
/// own slicing assigns to that slice; `sibling_slices` are the labelled
/// slices under the same element, so an unlabelled repeating slot takes
/// only the items none of them claims and a slice instance is never lifted
/// twice.
fn select<'v, 'a>(
    doc: &TreeDoc<'v, 'a>,
    profile: &CompiledProfile,
    path: &str,
    sibling_slices: &[&str],
    tx: &dyn TerminologyProvider,
) -> Option<(Vec<TreeDoc<'v, 'a>>, bool)> {
    let mut nodes: Vec<TreeDoc<'_, '_>> = alloc::vec![*doc];
    let mut element = String::new();
    let segs: Vec<&str> = path.split('.').collect();
    for (i, seg) in segs.iter().enumerate() {
        let (name, label) = seg.split_once(':').map(|(n, l)| (n, Some(l))).unwrap_or((seg, None));
        if !element.is_empty() {
            element.push('.');
        }
        element.push_str(name);
        let last = i + 1 == segs.len();
        let mut next: Vec<TreeDoc<'_, '_>> = Vec::new();
        for n in &nodes {
            // the member itself — never the `_name` carrier the document port
            // falls back to (that is lifted under its own key)
            let present = matches!(n.value(), Value::Object(kvs) if kvs.iter().any(|(k, _)| k.as_ref() == name));
            if present {
                next.extend(n.child_instances(name));
            }
        }
        if next.is_empty() {
            return None;
        }
        match label {
            Some(l) => {
                let slice = find_slice(profile, &element, l)?;
                next.retain(|inst| in_slice(slice, inst, tx));
                // One labelled input addresses one slice instance.
                next.truncate(1);
                if next.is_empty() {
                    return None;
                }
            }
            None if last && (next.len() > 1 || is_repeating(profile.resource_type, &element)) => {
                next.retain(|inst| {
                    !sibling_slices.iter().any(|sl| {
                        let l = sl.split_once(':').map(|(_, l)| l).unwrap_or("");
                        find_slice(profile, &element, l).is_some_and(|slice| in_slice(slice, inst, tx))
                    })
                });
                if next.is_empty() {
                    return None;
                }
                return Some((next, true));
            }
            None => {}
        }
        nodes = next;
    }
    nodes.truncate(1);
    Some((nodes, false))
}

/// Only taking a slot claims its instances. Probing for a missing
/// value, a conflict or a discriminator must leave coverage unchanged.
fn extract(
    doc: &TreeDoc<'_, '_>,
    profile: &CompiledProfile,
    path: &str,
    siblings: &[&str],
    tx: &dyn TerminologyProvider,
    covered: &mut BTreeSet<usize>,
) -> Option<Node> {
    let (nodes, array) = select(doc, profile, path, siblings, tx)?;
    covered.extend(nodes.iter().map(Document::identity));
    if array {
        Some(Node::Array(nodes.iter().map(|n| Node::from_value(n.value())).collect()))
    } else {
        Some(Node::from_value(nodes.first()?.value()))
    }
}

fn unlabelled(path: &str) -> String {
    path.split('.').map(|seg| seg.split(':').next().unwrap_or(seg)).collect::<Vec<_>>().join(".")
}

/// Lift `resource` (of the profile's type) into the profile's slots.
pub fn lift(profile: &'static CompiledProfile, resource: &[u8], validator: &Validator) -> Result<Lifted, LiftError> {
    lift_with(profile, resource, validator, &crate::terminology::Bundled)
}

/// [`lift`] with a terminology provider for the validation.
pub fn lift_with(
    profile: &'static CompiledProfile,
    resource: &[u8],
    validator: &Validator,
    tx: &dyn TerminologyProvider,
) -> Result<Lifted, LiftError> {
    let parsed = Parsed::parse(resource).map_err(|_| LiftError::NotAResource)?;
    let Some(Value::Str(rt)) = parsed.top_member("resourceType") else { return Err(LiftError::NotAResource) };
    if profile.resource_type != rt.as_ref() {
        return Err(LiftError::WrongResourceType);
    }
    let doc = &parsed.doc();
    let scoped = crate::terminology_context::ResourceProvider::for_document(tx, doc);
    let tx = scoped.as_ref().map_or(tx, |provider| provider as &dyn TerminologyProvider);
    let mut inputs: Vec<(String, Node)> = Vec::new();
    // Coverage belongs to a JSON instance, not a schema path shared
    // by every repetition. Identities are local to this parsed document.
    let mut covered = BTreeSet::new();
    let mut missing: Vec<&'static str> = Vec::new();

    // Split whole extension slots out of the pass-through array once.
    // Keep other extensions and every repetition, even on invalid input.
    let extensions: Vec<_> = profile.lowering.extension_slots().collect();
    let in_whole_extension = |path: &str| {
        let root = path.split('.').next().unwrap_or(path);
        extensions.iter().any(|(s, _)| s.path == root)
    };
    for key in PASS_THROUGH {
        if *key == "extension" && !extensions.is_empty() {
            let mut groups: Vec<(&str, Vec<Node>)> = Vec::new();
            for item in doc.child_instances("extension") {
                covered.insert(item.identity());
                let path = extensions
                    .iter()
                    .find(|(_, url)| item.scalars("$this.url").contains(url))
                    .map_or("extension", |(slot, _)| slot.path);
                let value = Node::from_value(item.value());
                if let Some((_, items)) = groups.iter_mut().find(|(k, _)| *k == path) {
                    items.push(value);
                } else {
                    groups.push((path, alloc::vec![value]));
                }
            }
            for (slot, _) in &extensions {
                let count = groups.iter().find(|(k, _)| *k == slot.path).map_or(0, |(_, items)| items.len());
                if count < slot.min as usize {
                    missing.push(slot.path);
                }
            }
            for (path, mut items) in groups {
                let single = extensions.iter().any(|(slot, _)| slot.path == path && slot.max == Max::Bounded(1));
                let value = if single && items.len() == 1 { items.remove(0) } else { Node::Array(items) };
                inputs.push((path.into(), value));
            }
            continue;
        }
        if let Some(v) = extract(doc, profile, key, &[], tx, &mut covered) {
            inputs.push((String::from(*key), v));
        }
    }
    if let Some(Value::Object(meta)) = doc.instances("$this.meta").first().map(|m| m.value()) {
        let rest: Vec<(String, Node)> = meta
            .iter()
            .filter(|(k, _)| k.as_ref() != "profile")
            .map(|(k, v)| (k.to_string(), Node::from_value(v)))
            .collect();
        if !rest.is_empty() {
            inputs.push((String::from("meta"), Node::Object(rest)));
        }
    }
    // the optional gates (`agent:user`, `action`): a slice or element lowering
    // opens only when an input reaches into it
    let gate_of = |path: &str| -> Option<&'static str> {
        let mut prefix = String::new();
        let mut gate = None;
        for seg in path.split('.') {
            if !prefix.is_empty() {
                prefix.push('.');
            }
            prefix.push_str(seg);
            if let Some((p, 0)) = profile.lowering.slices.iter().find(|(p, _)| *p == prefix) {
                gate = Some(*p);
            }
        }
        gate
    };
    for slot in profile.lowering.slots {
        // The whole object already includes every nested value. Child
        // constraints are validated on the instance, not separate inputs.
        if in_whole_extension(slot.path) {
            continue;
        }
        let keys: Vec<String> = if slot.ty == "choice" {
            let prefix = slot.path.rsplit_once('.').map(|(p, _)| alloc::format!("{p}.")).unwrap_or_default();
            slot.choices.iter().map(|c| alloc::format!("{prefix}{c}")).collect()
        } else {
            alloc::vec![slot.path.to_string()]
        };
        // the labelled slices under this element, from any slot inside them
        let mut siblings: Vec<&str> = profile
            .lowering
            .slots
            .iter()
            .filter_map(|s| {
                let first = s.path.split('.').next()?;
                let (base, _) = first.split_once(':')?;
                (base == slot.path).then_some(first)
            })
            .collect();
        siblings.sort();
        siblings.dedup();
        let mut found = false;
        for key in &keys {
            // a slot with slots of its own beneath it (`valueQuantity` over
            // `valueQuantity.value`) is lifted through those: the parts are
            // the record's, the rest of the container is the profile's
            let has_parts = profile
                .lowering
                .slots
                .iter()
                .any(|s| s.path.strip_prefix(key.as_str()).is_some_and(|r| r.starts_with('.')));
            if has_parts {
                found = true;
                continue;
            }
            // Only a slot actually extracted whole covers its subtree. A
            // composite represented by child slots can still carry other
            // content (Quantity.comparator, extensions, primitive carriers).
            if let Some(v) = extract(doc, profile, key, &siblings, tx, &mut covered) {
                inputs.push((key.clone(), v));
                found = true;
            }
            // the primitive's extension carrier (`_birthDate`), when the resource carries one
            let (parent, leaf) = key.rsplit_once('.').unwrap_or(("", key));
            let ext_key =
                if parent.is_empty() { alloc::format!("_{leaf}") } else { alloc::format!("{parent}._{leaf}") };
            if let Some(v) = extract(doc, profile, &ext_key, &[], tx, &mut covered) {
                inputs.push((ext_key, v));
                found = true;
            }
        }
        if !found && slot.min >= 1 {
            // an unlabelled slot whose instances its slices claimed (`subtype`
            // beside `subtype:anyRead`): the element is there, in the slices
            if !slot.path.contains(':') && siblings.iter().any(|sl| select(doc, profile, sl, &[], tx).is_some()) {
                continue;
            }
            // a labelled slot whose slice the profile does not compile (the
            // lowering table outstrips the slicing) is met by the element itself
            let label_unresolved = slot.path.split('.').find_map(|seg| seg.split_once(':')).is_some_and(|(base, _)| {
                let element = unlabelled(slot.path.split(':').next().unwrap_or(base));
                let label = slot.path.split(':').nth(1).map(|r| r.split('.').next().unwrap_or(r)).unwrap_or("");
                find_slice(profile, &element, label).is_none()
            });
            if label_unresolved && keys.iter().any(|k| select(doc, profile, &unlabelled(k), &[], tx).is_some()) {
                continue;
            }
            // a slot behind an optional gate (`agent:user.who` when no user was
            // given) is required only once the gate is open
            if let Some(gate) = gate_of(slot.path) {
                let reached = inputs.iter().any(|(k, _)| k == gate || k.starts_with(&alloc::format!("{gate}.")));
                if !reached {
                    continue;
                }
            }
            missing.push(slot.path);
        }
    }

    // A fixed code covers only its identity. Reuse the labelled parent
    // selected by the profile, never an array position from a flattened
    // path. Keep user data on the actual slice even when another slice
    // has a whole-element slot, or an unclaimed sibling is named whole.
    let mut concepts = Vec::new();
    let mut concept_codings = Vec::new();
    for &(path, _) in profile.lowering.fixed {
        if in_whole_extension(path) {
            continue;
        }
        let Some(parent) = path.strip_suffix(".code") else { continue };
        if crate::lower::direct_coding(profile, parent) {
            let Some((nodes, array)) = select(doc, profile, parent, &[], tx) else { continue };
            // A direct Coding can itself repeat (AuditEvent.subtype).
            // Claim the matching instance only. Other items remain extras.
            let fixed = profile.lowering.fixed;
            let Some(item) = nodes.iter().find(|n| {
                !array
                    || fixed.iter().all(|(p, expected)| {
                        p.rsplit_once('.').is_none_or(|(base, field)| {
                            base != parent || n.child_instances(field).iter().any(|v| v.as_scalar() == Some(*expected))
                        })
                    })
            }) else {
                continue;
            };
            if !covered.insert(item.identity()) {
                continue;
            }
            let has_data = matches!(item.value(), Value::Object(fields) if fields.iter().any(|(key, _)|
                !fixed.iter().any(|(p, _)| p.rsplit_once('.') == Some((parent, key.as_ref())))));
            // An existing input can already activate this fixed Coding.
            // Passing it again through a Coding slot would add a display
            // to an identity-only value during the round trip.
            let opens_gate = gate_of(parent).is_some_and(|gate| {
                !inputs.iter().any(|(k, _)| k == gate || k.strip_prefix(gate).is_some_and(|r| r.starts_with('.')))
            });
            if has_data || opens_gate {
                inputs.push((parent.into(), Node::from_value(item.value())));
            }
            continue;
        }
        let Some((concept, segment)) = parent.rsplit_once('.') else { continue };
        if segment.split(':').next() != Some("coding") || concepts.contains(&concept) {
            continue;
        }
        concepts.push(concept);
        let fixed: Vec<_> = crate::lower::fixed_codings(profile, concept).collect();
        if fixed.is_empty()
            || inputs.iter().any(|(key, _)| {
                key == concept || concept.strip_prefix(key.as_str()).is_some_and(|r| r.starts_with('.'))
            })
        {
            continue;
        }
        let Some((nodes, false)) = select(doc, profile, concept, &[], tx) else { continue };
        let Some(source) = nodes.first() else { continue };
        if covered.contains(&source.identity()) {
            continue;
        }
        let value = Node::from_value(source.value());
        let coding_path = alloc::format!("{concept}.coding");
        // A labelled parent scopes both the text and any extra codings.
        // Unlabelled top-level extras already have precise paths, e.g.
        // code.coding[1], that export carries separately.
        if concept.contains(':') {
            for name in ["text", "_text"] {
                let key = alloc::format!("{concept}.{name}");
                if let Some(v) = value.member(name) {
                    if !inputs.iter().any(|(k, _)| *k == key) {
                        covered.extend(source.child_instances(name).iter().map(Document::identity));
                        inputs.push((key, v.clone()));
                    }
                }
            }
        }
        let Some(Node::Array(items)) = value.member("coding") else { continue };
        if inputs.iter().any(|(k, _)| *k == coding_path) {
            continue;
        }
        let mut keep = Vec::new();
        let mut needs_input = false;
        concept_codings.push(coding_path.clone());
        let mut seen = BTreeSet::new();
        for (item, original) in items.iter().zip(source.child_instances("coding")) {
            let identity = fixed.iter().find(|(_, system, code)| crate::lower::identifies(item, system, code));
            if let Some((fixed_path, system, code)) = identity {
                // An optional fixed slice is not reconstructed by default.
                // Preserve it even when it consists of the identity alone.
                needs_input |= gate_of(fixed_path).is_some() || !seen.insert(*fixed_path);

                if let Node::Object(fields) = item {
                    needs_input |= fields.iter().any(|(k, v)| match k.as_str() {
                        "code" | "system" => false,
                        "display" => tx.display(system, code).as_deref() != v.as_str(),
                        _ => true,
                    });
                }
            } else if concept.contains(':') {
                needs_input = true;
            } else {
                continue;
            }
            covered.insert(original.identity());
            keep.push(item.clone());
        }
        if needs_input {
            inputs.push((coding_path.clone(), Node::Array(keep)));
        }
    }

    // a fixed leaf behind an optional gate that the record carries, when no
    // slot input opens that gate (`action` of an audit record): lifted as
    // itself, so lowering the inputs opens the gate again
    for (path, value) in profile.lowering.fixed {
        if in_whole_extension(path) {
            continue;
        }
        let Some(gate) = gate_of(path) else { continue };
        // a gate with slots of its own (an NPI identifier's value) is opened by
        // those; only a gate holding nothing but fixed leaves needs the leaf
        let has_slots =
            profile.lowering.slots.iter().any(|s| s.path == gate || s.path.starts_with(&alloc::format!("{gate}.")));
        let reached = inputs.iter().any(|(k, _)| k == gate || k.starts_with(&alloc::format!("{gate}.")));
        // a slice (`identifier:NPI`, `extension:race`) is opened by what the
        // record's own instance carries; only a plain gated element applies
        if gate.contains(':') || has_slots || reached {
            continue;
        }
        if let Some((nodes, false)) = select(doc, profile, path, &[], tx) {
            if let Some(n) = nodes.first().filter(|n| n.as_scalar() == Some(*value)) {
                inputs.push((path.to_string(), Node::from_value(n.value())));
            }
        }
    }

    // A fixed leaf covers a value only on the actual selected instance
    // and when lowering will write it. Array patterns have no single
    // conflicting instance. Coding arrays already matched by identity.
    let mut conflicts = Vec::new();
    let mut fixed = Vec::new();
    for &(path, expected) in profile.lowering.fixed {
        if in_whole_extension(path) {
            continue;
        }
        let active = gate_of(path).is_none_or(|gate| {
            inputs.iter().any(|(k, _)| k == gate || k.strip_prefix(gate).is_some_and(|r| r.starts_with('.')))
        });
        if active {
            fixed.push(unlabelled(path));
        }
        let Some((nodes, false)) = select(doc, profile, path, &[], tx) else { continue };
        let Some(n) = nodes.first() else { continue };
        let Some(given) = n.as_scalar() else { continue };
        if given == expected {
            // The system of an unrelated coding can match even when
            // its code differs. Only claim the matched pair above.
            let matched_by_pair =
                concept_codings.iter().any(|p| path.strip_prefix(p).is_some_and(|r| r.starts_with(['.', ':'])));
            if active && !matched_by_pair {
                covered.insert(n.identity());
            }
            continue;
        }
        let parent = path.rsplit_once('.').map(|(p, _)| p).unwrap_or("");
        let last = parent.rsplit('.').next().unwrap_or("");
        if !parent.is_empty() && !last.contains(':') && is_repeating(profile.resource_type, &unlabelled(parent)) {
            continue;
        }
        conflicts.push(Conflict { path, given: given.into(), fixed: expected });
    }
    let mut extras = Vec::new();
    walk_extras(doc.value(), "", "", &covered, &fixed, &mut extras);
    extras.sort();
    extras.dedup();

    let inputs = Node::Object(inputs).to_json();
    // the verdict: the resource as it declares itself, and against this
    // profile when it does not declare it
    let mut validation = validator.validate_unstored(resource, tx);
    if !validation.profiles.contains(&profile.name) {
        let report = crate::engine::validate_at(profile, doc, doc, tx, 0, Some(validator), None);
        validation.profiles.push(profile.name);
        if validation.profile.is_none() {
            validation.profile = Some(profile.name);
        }
        validation.report.issues.extend(report.issues);
    }
    Ok(Lifted { inputs, validation, missing, extras, conflicts })
}

/// Return whether this subtree contributed data. Keep both the FHIR
/// element path and the concrete path through its parent arrays. An
/// unclaimed item is named whole, without hiding a sibling's extra fields.
fn walk_extras(
    value: &Value<'_>,
    path: &str,
    indexed: &str,
    covered: &BTreeSet<usize>,
    fixed: &[String],
    out: &mut Vec<String>,
) -> bool {
    if covered.contains(&(value as *const Value<'_> as usize)) {
        return true;
    }
    let start = out.len();
    let mut taken = false;
    match value {
        Value::Object(fields) => {
            for (key, v) in fields {
                if path.is_empty() && NOT_DATA.contains(&key.as_ref()) {
                    continue;
                }
                let join =
                    |prefix: &str| if prefix.is_empty() { key.to_string() } else { alloc::format!("{prefix}.{key}") };
                let child = join(path);
                let location = join(indexed);
                if walk_extras(v, &child, &location, covered, fixed, out) {
                    taken = true;
                } else {
                    out.push(if indexed.matches('[').count() > 1 { location } else { child });
                }
            }
        }
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                let location = alloc::format!("{indexed}[{i}]");
                if walk_extras(item, path, &location, covered, fixed, out) {
                    taken = true;
                } else {
                    out.push(location);
                }
            }
        }
        _ => {}
    }
    // A profile can add fixed content to a singular container (code
    // or code.coding). Keep its unclaimed children separate for export.
    if !taken && !indexed.contains('[') && matches!(value, Value::Object(_) | Value::Array(_)) {
        taken = fixed.iter().any(|p| p.strip_prefix(path).is_some_and(|r| r.starts_with('.')));
    }
    if !taken && !path.is_empty() {
        out.truncate(start);
    }
    taken
}

impl Validator {
    /// Lift a resource into a profile's slots: `url` names a compiled
    /// profile, or is empty to take the most specific compiled profile the
    /// resource declares. See [`lift`](crate::lift).
    pub fn lift(&self, url: &str, resource: &[u8]) -> Result<Lifted, LiftError> {
        self.lift_with(url, resource, &crate::terminology::Bundled)
    }

    /// [`Validator::lift`] with a terminology provider for the validation.
    pub fn lift_with(&self, url: &str, resource: &[u8], tx: &dyn TerminologyProvider) -> Result<Lifted, LiftError> {
        let profile: &'static CompiledProfile = if url.is_empty() {
            let parsed = Parsed::parse(resource).map_err(|_| LiftError::NotAResource)?;
            let Some(Value::Str(rt)) = parsed.top_member("resourceType") else { return Err(LiftError::NotAResource) };
            let doc = parsed.doc();
            *crate::select_profiles(rt, &doc, &self.defaults).first().ok_or(LiftError::NoProfileDeclared)?
        } else {
            crate::resource_profile(url).ok_or(LiftError::UnknownProfile)?
        };
        lift_with(profile, resource, self, tx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_arrays_name_unclaimed_items_with_their_own_parent_index() {
        let parsed = Parsed::parse(br#"{"name":[{"given":["a","b"]},{"given":["c","d"]}]}"#).unwrap();
        let names = parsed.doc().child_instances("name");
        let covered = BTreeSet::from([
            names[0].child_instances("given")[1].identity(),
            names[1].child_instances("given")[0].identity(),
        ]);
        let mut out = Vec::new();
        walk_extras(parsed.value(), "", "", &covered, &[], &mut out);
        assert_eq!(out, ["name[0].given[0]", "name[1].given[1]"]);
    }
}
