//! Lowering — build a conformant resource from its *variable* data only.
//!
//! A compiled profile already fixes most of a resource (the codings, the
//! category, the UCUM system, the required slices). The host supplies the
//! slots the profile leaves open — `status`, `subject`, `effectiveDateTime`,
//! `valueQuantity.value` … — and gets back the full resource together with
//! its validation, so a lowered resource is never trusted unverified.
//!
//! Inputs are a JSON object keyed by slot path (see [`Slot`]): a labelled,
//! resource-relative path (`component:SystolicBP.valueQuantity.value`). A
//! value is coerced by the slot's type — a string into a `Reference`, a
//! number into a `Quantity`, `{system, code}` into a `CodeableConcept` — or
//! taken as given when it already has the type's JSON shape. A whole element
//! and inputs inside it (`code` and `code.text`) are merged in either order.
//! Unknown keys,
//! wrong kinds and values that collide with a fixed value are issues in the
//! returned validation, never dropped silently.
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::compiled::{CompiledProfile, Max, Slot};
use crate::json::Value;
use crate::node::Node;
use crate::terminology::TerminologyProvider;
use crate::validate::{IssueType, Report, Severity};
use crate::{Validation, Validator};

/// The outcome: the resource as JSON text, and its validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lowered {
    pub resource: String,
    pub validation: Validation,
}

/// Why lowering could not even start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LowerError {
    /// No compiled profile with that canonical URL.
    UnknownProfile,
    /// The inputs are not a JSON object.
    InputsNotAnObject,
}

impl core::fmt::Display for LowerError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            LowerError::UnknownProfile => "no compiled profile with that URL",
            LowerError::InputsNotAnObject => "inputs must be a JSON object",
        })
    }
}

impl core::error::Error for LowerError {}

/// A slot addressed by an input key: the resolved key and its type (for a
/// choice slot named by one of its concrete keys, that key's type).
struct Target<'p> {
    key: &'p str,
    ty: &'p str,
}

/// Members any resource may carry that no profile lists as a slot: taken as
/// given — the `id`, `contained` resources, narrative, extensions.
static PASS_THROUGH: &[Slot] = &[
    Slot { path: "id", ty: "id", choices: &[], min: 0, max: Max::Bounded(1), must_support: false },
    Slot { path: "contained", ty: "Resource", choices: &[], min: 0, max: Max::Star, must_support: false },
    Slot { path: "text", ty: "Narrative", choices: &[], min: 0, max: Max::Bounded(1), must_support: false },
    Slot { path: "extension", ty: "Extension", choices: &[], min: 0, max: Max::Star, must_support: false },
    Slot { path: "modifierExtension", ty: "Extension", choices: &[], min: 0, max: Max::Star, must_support: false },
    Slot { path: "language", ty: "code", choices: &[], min: 0, max: Max::Bounded(1), must_support: false },
    Slot { path: "implicitRules", ty: "uri", choices: &[], min: 0, max: Max::Bounded(1), must_support: false },
];

fn find_slot<'p>(profile: &'p CompiledProfile, key: &'p str) -> Option<Target<'p>> {
    // `_birthDate` / `component:SystolicBP._valueQuantity`: the primitive-
    // extension carrier of a scalar slot, or of a choice slot's concrete key,
    // placed verbatim
    let (prefix, leaf) = key.rsplit_once('.').map(|(p, l)| (Some(p), l)).unwrap_or((None, key));
    // A profile can fix one Coding in a CodeableConcept without fixing
    // its siblings, display, primitive carriers or the concept's text.
    // Only accept these companion inputs beside a compiled fixed code.
    if let Some(parent) = prefix {
        if matches!(leaf, "text" | "_text" | "coding") && fixed_codings(profile, parent).next().is_some() {
            return Some(Target {
                key,
                ty: match leaf {
                    "coding" => "Coding",
                    "text" => "string",
                    _ => "Element",
                },
            });
        }
    }
    if let Some(bare) = leaf.strip_prefix('_') {
        let bare_key = match prefix {
            Some(p) => alloc::format!("{p}.{bare}"),
            None => bare.to_string(),
        };
        let carried = profile.lowering.slots.iter().any(|s| {
            s.path == bare_key
                || (s.ty == "choice"
                    && s.path.rsplit_once('.').map(|(p, _)| Some(p)).unwrap_or(None) == prefix
                    && s.choices.contains(&bare))
        });
        return carried.then_some(Target { key, ty: "Element" });
    }
    for slot in profile.lowering.slots.iter().chain(PASS_THROUGH) {
        if slot.path == key {
            return Some(Target { key, ty: slot.ty });
        }
        if slot.ty == "choice" {
            let (prefix, _) = slot.path.rsplit_once('.').unwrap_or(("", slot.path));
            for choice in slot.choices {
                let full = if prefix.is_empty() { choice.to_string() } else { alloc::format!("{prefix}.{choice}") };
                if full == key {
                    return Some(Target { key, ty: choice_type(slot.path, choice) });
                }
            }
        }
    }
    // A fixed Coding outside a CodeableConcept (AuditEvent.type,
    // entity:patient.role, ...) may have additional host properties.
    if direct_coding(profile, key) {
        return Some(Target { key, ty: "Coding" });
    }
    // a fixed leaf the profile gates behind an optional element (`action`
    // patterned but 0..1): giving it is how a host reaches the gate — the
    // value must then agree, which step 2 checks
    if profile.lowering.fixed.iter().any(|(p, _)| *p == key) {
        return leaf_type(profile.resource_type, key).map(|ty| Target { key, ty });
    }
    None
}

pub(crate) fn direct_coding(profile: &CompiledProfile, path: &str) -> bool {
    path.rsplit('.').next().is_some_and(|seg| unlabelled(seg) != "coding")
        && profile.lowering.fixed.iter().any(|(p, _)| p.strip_suffix(".code") == Some(path))
        && leaf_type(profile.resource_type, path) == Some("Coding")
}

/// Coding paths and their required identities under this exact labelled
/// concept. A fixed code in another slice cannot claim this slice's data.
pub(crate) fn fixed_codings<'a>(
    profile: &CompiledProfile,
    concept: &'a str,
) -> impl Iterator<Item = (&'static str, &'static str, &'static str)> + 'a {
    let fixed = profile.lowering.fixed;
    fixed.iter().filter_map(move |&(path, code)| {
        let parent = path.strip_suffix(".code")?;
        let (base, segment) = parent.rsplit_once('.')?;
        if base != concept || unlabelled(segment) != "coding" {
            return None;
        }
        let (_, system) = fixed.iter().find(|(p, _)| p.strip_suffix(".system") == Some(parent))?;
        Some((parent, *system, code))
    })
}

pub(crate) fn identifies(item: &Node, system: &str, code: &str) -> bool {
    item.member("system").and_then(Node::as_str) == Some(system)
        && item.member("code").and_then(Node::as_str) == Some(code)
}

/// `value[x]` + `valueDateTime` → `dateTime`; `valueQuantity` → `Quantity`.
fn choice_type<'a>(slot_path: &str, choice: &'a str) -> &'a str {
    let stem = slot_path.rsplit('.').next().unwrap_or(slot_path).trim_end_matches("[x]");
    let rest = &choice[stem.len()..];
    // primitives are lowercase type names; complex types keep their case
    match rest {
        "String" => "string",
        "Boolean" => "boolean",
        "Integer" => "integer",
        "Decimal" => "decimal",
        "Date" => "date",
        "DateTime" => "dateTime",
        "Time" => "time",
        "Instant" => "instant",
        "Uri" => "uri",
        "Code" => "code",
        "Canonical" => "canonical",
        "Base64Binary" => "base64Binary",
        "Markdown" => "markdown",
        "Id" => "id",
        "Oid" => "oid",
        "PositiveInt" => "positiveInt",
        "UnsignedInt" => "unsignedInt",
        _ => rest,
    }
}

/// Is the element at labelled `path` an array in the JSON, per the base spec?
/// A profile may cut a repeating element to 0..1 (`Coverage.payor`) but the
/// wire shape stays an array.
fn base_repeats(resource_type: &'static str, path: &str) -> bool {
    let mut ctx: Option<&'static str> = Some(resource_type);
    let mut segs = path.split('.').peekable();
    while let Some(seg) = segs.next() {
        let name = unlabelled(seg);
        let Some(c) = ctx else { return false };
        if segs.peek().is_none() {
            return crate::typing::repeats(c, name);
        }
        ctx = crate::typing::child(c, name).map(|ch| ch.ctx);
    }
    false
}

fn unlabelled(seg: &str) -> &str {
    seg.split(':').next().unwrap_or(seg)
}

/// The FHIR type of the element at labelled `path`, per the base spec.
fn leaf_type(resource_type: &'static str, path: &str) -> Option<&'static str> {
    let mut ctx: &'static str = resource_type;
    let mut ty = None;
    for seg in path.split('.') {
        let ch = crate::typing::child(ctx, unlabelled(seg))?;
        ctx = ch.ctx;
        ty = Some(ch.ty);
    }
    ty
}

fn is_quantity(ty: &str) -> bool {
    matches!(ty, "Quantity" | "SimpleQuantity" | "Age" | "Duration" | "Count" | "Distance" | "MoneyQuantity")
}

/// A fixed leaf's value as the JSON kind its type has: the generator keeps
/// every fixed value as text (`"true"`, `"4"`), the wire does not.
fn fixed_node(ty: Option<&str>, value: &str) -> Node {
    match ty {
        Some("boolean") => Node::Bool(value == "true"),
        Some("integer" | "positiveInt" | "unsignedInt" | "decimal") => Node::Number(value.into()),
        _ => Node::Str(value.into()),
    }
}

/// Does a node carry a fixed value (as text)?
fn agrees(node: &Node, value: &str) -> bool {
    match node {
        Node::Str(s) => s == value,
        Node::Bool(b) => (*b && value == "true") || (!*b && value == "false"),
        Node::Number(n) => n == value,
        _ => false,
    }
}

/// Walk / create the node at a labelled path. Repeating elements become
/// arrays; a labelled segment selects (or creates) the array element that
/// belongs to that slice, so every leaf of `category:VSCat` lands in the same
/// instance; an unlabelled repeating segment takes the first element.
fn place<'n>(
    root: &'n mut Node,
    path: &str,
    resource_type: &'static str,
    instances: &mut Vec<(String, usize)>,
) -> &'n mut Node {
    let mut node = root;
    // the labelled path so far: `component:systolic.code.coding` and
    // `component:diastolic.code.coding` are different arrays
    let mut prefix = String::new();
    let mut ctx: Option<&'static str> = Some(resource_type);
    for seg in path.split('.') {
        let name = unlabelled(seg);
        let label = seg.split_once(':').map(|(_, l)| l);
        if !prefix.is_empty() {
            prefix.push('.');
        }
        prefix.push_str(seg);
        // whether this element repeats, and the typing of its children, come
        // from the base spec's element table
        let repeats = ctx.is_some_and(|c| crate::typing::repeats(c, name));
        ctx = ctx.and_then(|c| crate::typing::child(c, name).map(|ch| ch.ctx));
        if repeats {
            let arr = node.member_or_insert(name, Node::Array(Vec::new()));
            if !matches!(arr, Node::Array(_)) {
                *arr = Node::Array(Vec::new());
            }
            let Node::Array(items) = arr else { unreachable!() };
            let instance_key = if label.is_some() { prefix.clone() } else { alloc::format!("{prefix}:") };
            let idx = match instances.iter().find(|(k, _)| *k == instance_key) {
                Some((_, i)) => *i,
                None => {
                    // an unlabelled slot under a repeating element reuses the first instance
                    let i = if label.is_none() && !items.is_empty() {
                        0
                    } else {
                        items.push(Node::Object(Vec::new()));
                        items.len() - 1
                    };
                    instances.push((instance_key, i));
                    i
                }
            };
            node = &mut items[idx];
        } else {
            node = node.member_or_insert(name, Node::Object(Vec::new()));
        }
    }
    node
}

/// The labelled path of the first element on the way to `path` that is already
/// present in a shape nothing can be placed inside (`birthDate` for
/// `birthDate.extension:birthTime`). [`place`] would replace it.
fn obstruction<'p>(
    root: &Node,
    path: &'p str,
    resource_type: &'static str,
    instances: &[(String, usize)],
) -> Option<&'p str> {
    let mut node = root;
    let mut ctx: Option<&'static str> = Some(resource_type);
    let mut end = 0;
    for seg in path.split('.') {
        let name = unlabelled(seg);
        end += seg.len();
        let prefix = &path[..end];
        end += 1;
        let repeats = ctx.is_some_and(|c| crate::typing::repeats(c, name));
        ctx = ctx.and_then(|c| crate::typing::child(c, name).map(|ch| ch.ctx));
        let found = node.member(name)?;
        node = match (repeats, found) {
            (false, _) => found,
            (true, Node::Array(items)) => {
                let bound = instances.iter().find(|(k, _)| match k.strip_suffix(':') {
                    Some(plain) => !seg.contains(':') && plain == prefix,
                    None => k == prefix,
                });
                let i = match bound {
                    Some((_, i)) => *i,
                    None if seg.contains(':') => return None,
                    None => 0,
                };
                items.get(i)?
            }
            _ => return Some(prefix),
        };
        if !matches!(node, Node::Object(_)) {
            return Some(prefix);
        }
    }
    None
}

/// The inputs in the order they are placed: the host's, except that a whole
/// element goes before the inputs that name something inside it. The parts then
/// join the whole whichever was written first. A whole array only appends to its
/// field, so it keeps its place.
fn placement_order(resource_type: &'static str, keys: &[&str]) -> Vec<usize> {
    let mut sorted: Vec<usize> = (0..keys.len()).collect();
    sorted.sort_by_key(|&i| (keys[i], i));
    let mut placed = alloc::vec![false; keys.len()];
    let mut order = Vec::with_capacity(keys.len());
    for (i, key) in keys.iter().enumerate() {
        for (dot, _) in key.match_indices('.') {
            let whole = &key[..dot];
            let from = sorted.partition_point(|&j| keys[j] < whole);
            let same = sorted[from..].iter().copied().take_while(|&j| keys[j] == whole);
            let slice = whole.rsplit('.').next().is_some_and(|seg| seg.contains(':'));
            for j in same {
                if !placed[j] && (slice || !base_repeats(resource_type, whole)) {
                    placed[j] = true;
                    order.push(j);
                }
            }
        }
        if !placed[i] {
            placed[i] = true;
            order.push(i);
        }
    }
    order
}

/// Put `node` at `key` unless a different value is already there: two inputs
/// that disagree are an issue, and the first one placed stays.
fn put(holder: &mut Node, name: &str, node: Node, key: &str, issues: &mut Report) {
    match holder.member(name) {
        None => *holder.member_or_insert(name, Node::Null) = node,
        Some(existing) if *existing == node => {}
        Some(_) => issues.push(
            Severity::Error,
            IssueType::Value,
            key,
            alloc::format!("'{key}' gives '{name}' a second, different value"),
        ),
    }
}

/// Coerce an input for a slot of type `ty`; `None` when the kind is wrong.
fn coerce(ty: &str, v: &Value<'_>) -> Option<Node> {
    let is_primitive_str = |v: &Value<'_>| matches!(v, Value::Str(_));
    Some(match ty {
        "boolean" => match v {
            Value::Bool(_) => Node::from_value(v),
            _ => return None,
        },
        "integer" | "positiveInt" | "unsignedInt" | "decimal" => match v {
            Value::Number(_) => Node::from_value(v),
            _ => return None,
        },
        "date" | "dateTime" | "instant" | "time" => match v {
            Value::Str(s) if crate::temporal::parse(s).is_some() => Node::from_value(v),
            _ => return None,
        },
        "string" | "code" | "id" | "markdown" | "uri" | "url" | "canonical" | "oid" | "uuid" | "base64Binary" => {
            if is_primitive_str(v) {
                Node::from_value(v)
            } else {
                return None;
            }
        }
        "Reference" => match v {
            Value::Str(s) => Node::Object(alloc::vec![("reference".into(), Node::Str(s.to_string()))]),
            Value::Object(_) => Node::from_value(v),
            _ => return None,
        },
        "Quantity" | "SimpleQuantity" | "Age" | "Duration" | "Count" | "Distance" | "MoneyQuantity" => match v {
            Value::Number(_) => Node::Object(alloc::vec![("value".into(), Node::from_value(v))]),
            Value::Object(_) => Node::from_value(v),
            _ => return None,
        },
        "CodeableConcept" => match v {
            Value::Str(s) => Node::Object(alloc::vec![("text".into(), Node::Str(s.to_string()))]),
            Value::Object(kvs) => {
                // a coding shorthand {system, code[, display]} becomes one coding
                if kvs.iter().any(|(k, _)| k == "code") && !kvs.iter().any(|(k, _)| k == "coding" || k == "text") {
                    Node::Object(alloc::vec![("coding".into(), Node::Array(alloc::vec![Node::from_value(v)]))])
                } else {
                    Node::from_value(v)
                }
            }
            _ => return None,
        },
        "choice" => return None,
        // a primitive's extension carrier: an object, placed as given
        "Element" => match v {
            Value::Object(_) => Node::from_value(v),
            _ => return None,
        },
        _ => match v {
            Value::Object(_) | Value::Array(_) => Node::from_value(v),
            _ => return None,
        },
    })
}

/// Build the resource for `profile` from `inputs`, and validate it (with the
/// bundled terminology).
pub fn lower(
    profile: &CompiledProfile,
    inputs: &Value<'_>,
    validator: Option<&Validator>,
) -> Result<Lowered, LowerError> {
    lower_with(profile, inputs, validator, &crate::terminology::Bundled)
}

/// A coding given as `{system, code}` without a display gets the one the
/// seam knows. Only for a node that *is* a coding — never inferred from shape.
fn fill_display(coding: &mut Node, tx: &dyn TerminologyProvider) {
    let Node::Object(kvs) = coding else { return };
    if kvs.iter().any(|(k, _)| k == "display") {
        return;
    }
    let text = |name: &str| match kvs.iter().find(|(k, _)| k == name) {
        Some((_, Node::Str(s))) => Some(s.clone()),
        _ => None,
    };
    if let (Some(system), Some(code)) = (text("system"), text("code")) {
        if let Some(d) = tx.display(&system, &code) {
            kvs.push(("display".into(), Node::Str(d)));
        }
    }
}

/// Every coding under a `CodeableConcept` / `Coding` typed input.
fn fill_displays(node: &mut Node, ty: &str, tx: &dyn TerminologyProvider) {
    match ty {
        "Coding" => fill_display(node, tx),
        "CodeableConcept" => {
            if let Node::Object(kvs) = node {
                if let Some((_, Node::Array(codings))) = kvs.iter_mut().find(|(k, _)| k == "coding") {
                    for c in codings {
                        fill_display(c, tx);
                    }
                }
            }
        }
        _ => {}
    }
}

/// [`lower`] with a terminology provider for the validation and for displays.
pub fn lower_with(
    profile: &CompiledProfile,
    inputs: &Value<'_>,
    validator: Option<&Validator>,
    tx: &dyn TerminologyProvider,
) -> Result<Lowered, LowerError> {
    let Value::Object(members) = inputs else { return Err(LowerError::InputsNotAnObject) };
    let id = members.iter().find(|(key, _)| key.as_ref() == "id").and_then(|(_, value)| match value {
        Value::Str(id) => Some(id.as_ref()),
        _ => None,
    });
    let scoped = crate::terminology_context::ResourceProvider::new(tx, profile.resource_type, id);
    let tx = &scoped as &dyn TerminologyProvider;
    let l = profile.lowering;
    let mut issues = Report::default();
    let mut root = Node::Object(alloc::vec![
        ("resourceType".into(), Node::Str(profile.resource_type.into())),
        (
            "meta".into(),
            Node::Object(alloc::vec![("profile".into(), Node::Array(alloc::vec![Node::Str(profile.url.into())]))])
        ),
    ]);
    let mut instances: Vec<(String, usize)> = Vec::new();
    // elements an input or a fixed leaf could not be placed inside, once reported
    let mut refused: Vec<String> = Vec::new();

    let extensions: Vec<_> = l.extension_slots().collect();
    // 1. the host's inputs
    let keys: Vec<&str> = members.iter().map(|(key, _)| key.as_ref()).collect();
    for (key, value) in placement_order(profile.resource_type, &keys).into_iter().map(|i| &members[i]) {
        // `meta` is the record's, all but its `profile` (the profile's):
        // security labels, tags, source, version kept beside the declaration
        if key.as_ref() == "meta" {
            if let Value::Object(given) = value {
                if let Some(Node::Object(meta)) = root.member_mut("meta") {
                    for (k, v) in given {
                        if k.as_ref() != "profile" && !meta.iter().any(|(m, _)| m == k.as_ref()) {
                            meta.push((k.to_string(), Node::from_value(v)));
                        }
                    }
                }
            } else {
                issues.push(Severity::Error, IssueType::Structure, key, "'meta' must be an object".into());
            }
            continue;
        }
        let Some(target) = find_slot(profile, key) else {
            issues.push(
                Severity::Error,
                IssueType::Structure,
                key,
                alloc::format!("'{key}' is not an input of {}", profile.name),
            );
            continue;
        };
        if let Some((slice, _)) = target.key.split_once('.') {
            if extensions.iter().any(|(s, _)| s.path == slice) && members.iter().any(|(k, _)| k == slice) {
                issues.push(
                    Severity::Error,
                    IssueType::Structure,
                    key,
                    alloc::format!("'{slice}' expects either a whole extension or child inputs, not both"),
                );
                continue;
            }
        }
        // a whole slice is placed at its own path, anything else inside its parent's
        let slice = target.key.rsplit('.').next().is_some_and(|leaf| leaf.contains(':'));
        let holder = if slice { Some(target.key) } else { target.key.rsplit_once('.').map(|(p, _)| p) };
        if let Some(at) = holder.and_then(|path| obstruction(&root, path, profile.resource_type, &instances)) {
            issues.push(
                Severity::Error,
                IssueType::Structure,
                key,
                alloc::format!("'{key}' cannot be placed: '{at}' already holds a value with no room for it"),
            );
            refused.push(at.into());
            continue;
        }
        let repeats = base_repeats(profile.resource_type, target.key);
        let node = match (repeats, value) {
            (true, Value::Array(xs)) => {
                let mut items = Vec::new();
                for x in xs {
                    match coerce(target.ty, x) {
                        Some(n) => items.push(n),
                        None => {
                            issues.push(
                                Severity::Error,
                                IssueType::Value,
                                key,
                                alloc::format!("'{key}' expects {} values", target.ty),
                            );
                            continue;
                        }
                    }
                }
                Node::Array(items)
            }
            (true, v) => match coerce(target.ty, v) {
                Some(n) => Node::Array(alloc::vec![n]),
                None => {
                    issues.push(
                        Severity::Error,
                        IssueType::Value,
                        key,
                        alloc::format!("'{key}' expects a {}", target.ty),
                    );
                    continue;
                }
            },
            (false, Value::Array(xs)) if xs.len() == 1 => match coerce(target.ty, &xs[0]) {
                Some(n) => n,
                None => {
                    issues.push(
                        Severity::Error,
                        IssueType::Value,
                        key,
                        alloc::format!("'{key}' expects a {}", target.ty),
                    );
                    continue;
                }
            },
            (false, v) => match coerce(target.ty, v) {
                Some(n) => n,
                None => {
                    issues.push(
                        Severity::Error,
                        IssueType::Value,
                        key,
                        alloc::format!("'{key}' expects a {}", target.ty),
                    );
                    continue;
                }
            },
        };
        let mut node = node;
        match &mut node {
            Node::Array(items) => items.iter_mut().for_each(|n| fill_displays(n, target.ty, tx)),
            n => fill_displays(n, target.ty, tx),
        }
        let (parent, leaf) = match target.key.rsplit_once('.') {
            Some((p, l)) => (Some(p), l),
            None => (None, target.key),
        };
        if target.ty == "Extension" && target.key.starts_with("extension:") {
            // A whole Extension slot can repeat. Give each instance its
            // own fixed URL, then append through the ordinary array path.
            let fixed = extensions.iter().find(|(s, _)| s.path == target.key);
            if let (Some((_, url)), Node::Array(items)) = (fixed, &mut node) {
                if items.is_empty() {
                    continue;
                }
                for item in items {
                    if !matches!(item, Node::Object(_)) {
                        issues.push(Severity::Error, IssueType::Value, key, "expected an extension object".into());
                        continue;
                    }
                    let supplied = item.member_or_insert("url", Node::Str((*url).into()));
                    if supplied.as_str() != Some(*url) {
                        issues.push(
                            Severity::Error,
                            IssueType::Value,
                            key,
                            alloc::format!("'{key}.url' is fixed to '{url}' by the profile"),
                        );
                    }
                }
            }
        } else if leaf.contains(':') {
            // a slice given as a whole (`identifier:ihi`): merge into that
            // slice's instance, so the profile's fixed leaves join it
            let instance = place(&mut root, target.key, profile.resource_type, &mut instances);
            let given = match node {
                Node::Array(mut xs) if xs.len() == 1 => xs.remove(0),
                Node::Array(_) => {
                    issues.push(
                        Severity::Error,
                        IssueType::Structure,
                        key,
                        alloc::format!("'{key}' takes one object (a slice instance)"),
                    );
                    continue;
                }
                n => n,
            };
            match given {
                Node::Object(kvs) => {
                    for (k, v) in kvs {
                        put(instance, &k, v, key, &mut issues);
                    }
                }
                _ => issues.push(Severity::Error, IssueType::Value, key, alloc::format!("'{key}' expects an object")),
            }
            continue;
        }
        let holder = match parent {
            Some(p) => place(&mut root, p, profile.resource_type, &mut instances),
            None => &mut root,
        };
        let leaf_name = unlabelled(leaf);
        match (repeats, node) {
            // repeating slots accumulate: `identifier` and `identifier:ihi` can both contribute
            (true, Node::Array(items)) => {
                let arr = holder.member_or_insert(leaf_name, Node::Array(Vec::new()));
                match arr {
                    Node::Array(existing) => existing.extend(items),
                    _ => issues.push(
                        Severity::Error,
                        IssueType::Structure,
                        key,
                        alloc::format!(
                            "'{key}' adds to '{leaf_name}', which was given as something other than an array"
                        ),
                    ),
                }
            }
            (_, node) => put(holder, leaf_name, node, key, &mut issues),
        }
    }

    // Only child inputs create labelled instances through place().
    // Snapshot this before binding pass-through arrays. For a complete,
    // absent or rejected whole slot, none of its fixed descendants
    // should construct another extension, even a required nested slice.
    let whole: Vec<_> = extensions
        .iter()
        .filter_map(|(s, _)| (!instances.iter().any(|(k, _)| k == s.path)).then_some(s.path))
        .collect();
    let in_whole_extension = |path: &str| whole.contains(&path.split('.').next().unwrap_or(path));

    // Which slices are live: the required ones, and any optional one an input reaches into.
    let key_reaches = |slice: &str| {
        members
            .iter()
            .any(|(k, _)| k.as_ref() == slice || (k.starts_with(slice) && k.as_bytes().get(slice.len()) == Some(&b'.')))
    };
    let active = |path: &str| -> bool {
        if in_whole_extension(path) {
            return false;
        }
        let mut prefix = String::new();
        for seg in path.split('.') {
            if !prefix.is_empty() {
                prefix.push('.');
            }
            prefix.push_str(seg);
            if let Some((_, min)) = l.slices.iter().find(|(p, _)| *p == prefix) {
                if *min == 0 && !key_reaches(&prefix) {
                    return false;
                }
            }
        }
        true
    };

    // A required URL slice can already be present in the host's whole
    // extension array. Bind its labelled path before placing fixed leaves
    // so we do not append a second, value-less extension. Keep duplicates
    // in the array for the profile's cardinality check.
    for (path, url) in l.fixed {
        let Some(slice) = path.strip_suffix(".url") else { continue };
        let Some((field @ ("extension" | "modifierExtension"), label)) = slice.split_once(':') else { continue };
        if label.contains('.') || instances.iter().any(|(key, _)| key == slice) {
            continue;
        }
        if let Some(Node::Array(items)) = root.member(field) {
            if let Some(i) = items.iter().position(|item| item.member("url").and_then(Node::as_str) == Some(*url)) {
                instances.push((slice.into(), i));
            }
        }
    }

    // A supplied Coding may be in any position. Bind its fixed leaves
    // to that same instance, leaving other codings and host labels intact.
    for (key, _) in members {
        let Some(concept) = key.strip_suffix(".coding") else { continue };
        if in_whole_extension(concept) {
            continue;
        }
        if obstruction(&root, concept, profile.resource_type, &instances).is_some() {
            continue;
        }
        for (coding, system, code) in fixed_codings(profile, concept) {
            let holder = place(&mut root, concept, profile.resource_type, &mut instances);
            let Some(Node::Array(items)) = holder.member_mut("coding") else { continue };
            let plain = coding.ends_with(".coding");
            let index = items.iter().position(|item| identifies(item, system, code));
            let i = match index {
                Some(i) => i,
                // An unlabelled pattern requires a matching instance, not
                // a specific position. Reserve a new one instead of binding
                // its leaves to the first unrelated coding in the array.
                None if plain && active(coding) => {
                    items.push(Node::Object(Vec::new()));
                    items.len() - 1
                }
                None => continue,
            };
            let key = if plain { alloc::format!("{coding}:") } else { coding.into() };
            instances.push((key, i));
        }
    }

    // 2. the profile's fixed leaves, where their slice is live; a host value
    //    that disagrees with a fixed value is an error, not overwritten
    for (path, value) in l.fixed {
        if !active(path) {
            continue;
        }
        let (parent, leaf) = path.rsplit_once('.').unwrap_or(("", path));
        if let Some(at) =
            (!parent.is_empty()).then(|| obstruction(&root, parent, profile.resource_type, &instances)).flatten()
        {
            if !refused.iter().any(|r| r == at) {
                issues.push(
                    Severity::Error,
                    IssueType::Structure,
                    path,
                    alloc::format!("'{path}' is fixed by the profile, but '{at}' was given with no room for it"),
                );
                refused.push(at.into());
            }
            continue;
        }
        let holder =
            if parent.is_empty() { &mut root } else { place(&mut root, parent, profile.resource_type, &mut instances) };
        let leaf_name = unlabelled(leaf);
        match holder.member_mut(leaf_name) {
            Some(existing) if agrees(existing, value) => {}
            Some(existing) => {
                let mut text = String::new();
                existing.write(&mut text);
                issues.push(
                    Severity::Error,
                    IssueType::Value,
                    path,
                    alloc::format!("'{path}' is fixed to '{value}' by the profile (input gave {text})"),
                );
            }
            None => {
                if let Node::Object(kvs) = holder {
                    kvs.push((leaf_name.into(), fixed_node(leaf_type(profile.resource_type, path), value)));
                }
                // a fixed coding (`….coding.code`, `….coding:label.code`) may
                // carry the display the seam knows
                let in_coding = parent.rsplit('.').next().is_some_and(|seg| unlabelled(seg) == "coding");
                if leaf_name == "code" && in_coding {
                    fill_display(holder, tx);
                }
            }
        }
    }

    // 3. a Quantity whose unit the profile fixes as a UCUM `code` and the
    //    host gave a value for but no `unit`: the code is the unit — the
    //    profile's own content, not a guess (`mm[Hg]` is a unit string as
    //    UCUM writes it); a host that has a display unit still gives one
    for (path, value) in l.fixed {
        let Some((parent, "code")) = path.rsplit_once('.') else { continue };
        if !active(path) || !leaf_type(profile.resource_type, parent).is_some_and(is_quantity) {
            continue;
        }
        if obstruction(&root, parent, profile.resource_type, &instances).is_some() {
            continue;
        }
        let holder = place(&mut root, parent, profile.resource_type, &mut instances);
        if let Node::Object(kvs) = holder {
            let at = kvs.iter().position(|(m, _)| m == "value");
            if let Some(i) = at.filter(|_| !kvs.iter().any(|(m, _)| m == "unit")) {
                // right after the value, where a host's own unit would sit
                kvs.insert(i + 1, ("unit".into(), Node::Str((*value).into())));
            }
        }
    }

    let mut resource = String::new();
    root.write(&mut resource);
    let mut validation = match validator {
        Some(v) => v.validate_unstored(resource.as_bytes(), tx),
        None => crate::validate_bytes_with(resource.as_bytes(), tx),
    };
    // input problems come first; the conformance findings follow
    let conformance = core::mem::take(&mut validation.report.issues);
    validation.report.issues = issues.issues;
    validation.report.issues.extend(conformance);
    Ok(Lowered { resource, validation })
}
