#!/usr/bin/env python3
"""Generate a Rust `CompiledProfile` from a FHIR StructureDefinition snapshot.

The codegen step of fhir-pods: read the pre-computed `snapshot.element` the
published packages already ship, and emit a compiled, embeddable profile (our
own IR — see docs/domain-model.md).

Emits:
  * one `ElementConstraint` per non-sliced element carrying an enforceable
    constraint — cardinality (min / bounded max), a scalar fixed value, or a
    required-strength binding on a coded element. Nested paths are emitted;
    the engine evaluates cardinality per parent instance.
  * one `Slicing` per sliced element with at least one discriminable slice.
    A slice's discriminators are resolved from the snapshot, in order:
      - `type` on `$this`     → the concrete choice key (`valueQuantity`)
      - `value` / `pattern`   → the slice sub-element's scalar fixed value at the
                                 discriminator path → a scalar fixed inside a
                                 nested slice → the extension URL → the slice's
                                 own object pattern → what the slice's external
                                 profile fixes at that path.
    An object pattern (`patternCodeableConcept`) becomes a `Pattern`
    discriminator: ONE instance of the repeating element must carry every leaf.
    Slice sub-element constraints are emitted with `$this.`-relative paths.
  * every `constraint` (FHIRPath invariant) with the element's type codes.
  * the profile's must-support element paths.

Deferred (listed in the file header, not emitted): nested slicing (an id with
two ':'), slices whose discriminator cannot be resolved, the object pattern
itself (its cardinality is kept), and mustSupport-only elements.

Licence rule: only scalar fixed[x] values are emitted (uri/code/string). A
fixed SNOMED coding therefore contributes `system` + `code` — its display is
never emitted (the code is a reference; the display is licensed content).

Usage:
    gen_profile.py <StructureDefinition.json> <out.rs> "<package id version>"
"""
import json
import re
import os
import sys
from dataclasses import dataclass, field

SCALAR = (str, int, float)

# JSON-shape rules the base spec attaches to every element; not profile
# semantics, and they use FHIRPath outside the core (children(), value xor).
STRUCTURAL_INVARIANTS = {"ele-1", "ext-1"}


# --- the snapshot's constraints, read ----------------------------------------

def scalar_fixed(e):
    """The element's scalar fixed[x] / pattern[x] value, if any."""
    for k, v in e.items():
        if k.startswith(("fixed", "pattern")) and isinstance(v, SCALAR):
            return "true" if v is True else "false" if v is False else str(v)
    return None


def object_fixed(e):
    """The element's object / array fixed[x] / pattern[x], if any."""
    for k, v in e.items():
        if k.startswith(("fixed", "pattern")) and isinstance(v, (dict, list)):
            return v
    return None


# A datatype's own required bindings (`ContactPoint.system`, `Timing.repeat.
# periodUnit`), by base path: the shape walk checks these on every object of
# the type (`typemap::BASE_BINDINGS`), so a snapshot that merely restates one
# where it expanded the datatype (UK Core's `Patient.telecom.system`) is not
# compiled a second time — a profile that binds the element tighter still is.
DATATYPE_BINDINGS = {}


def index_datatype_bindings(load):
    for name in sorted(DATATYPE_CODES):
        sd = load(DATATYPE_URL + name)
        if not sd or sd.get("kind") != "complex-type":
            continue
        for e in (sd.get("snapshot") or {}).get("element", []):
            b = e.get("binding") or {}
            if b.get("strength") == "required" and b.get("valueSet"):
                DATATYPE_BINDINGS[e["path"]] = b["valueSet"].split("|")[0]


# The base package's own datatype profiles (`SimpleQuantity`, `MoneyQuantity`)
# that a profile puts on an element the base definition does not: carried
# onto the element's rule (`Rule.datatype_profiles`) and applied whole
# by the engine, from `typemap::DATATYPE_PROFILES` — an extension's
# `value[x]` typed `Quantity` / `SimpleQuantity`
# (`medicationdispense-quantityRemaining`). One the base element already
# names is the shape walk's (`typemap::ELEMENT_PROFILES`), so it is not
# carried twice. A base datatype profile that cannot be applied whole stops
# the generator. An IG's own datatype profile an element is held to alone
# (`NzAddress`) is carried the same way, by its canonical, and applied as
# the registry's compiled profile (`ig_datatype_profile`; docs/scope.md).
# Set by `emit` from its resolver.
# Carried sparsely: `DATATYPE_ROWS` gathers one row per such element across
# every profile `emit` writes — (profile url, slice label or "", element
# path, type code, profile canonical) — and gen_all.py writes them to the
# registry's `DATATYPE_PROFILE_ELEMENTS` (106 rows in the shipped registry; a
# field on every constraint cost the wasm artefact ~117 KB).
LOAD = None
DATATYPE_ROWS = []
BASE_ELEMENT_TYPE_PROFILES = {}


def ig_datatype_profile(code, urls):
    """The IG's own datatype profile an element's type holds it to, as one
    `DATATYPE_ROWS` canonical, or None when there is nothing to apply.

    A type that also lists its base datatype (AU Core's `Patient.address`:
    `Address` or `au-address`; every AU identifier list starts with
    `Identifier`) asks for conformance to any ONE of them, and the base is
    the shape walk's — nothing more to apply (probed: an address breaking
    every `au-address` rule is valid to the reference validator). One IG
    profile alone (`NzAddress`, `NzContactpoint`, CA's `profile-identifier`)
    is compiled into the registry by gen_all.py and applied whole by the
    engine. Two or more with no base among them is an any-of the engine
    does not evaluate: the canonicals joined by a space, which names no
    compiled profile, so the engine reports the element `not-supported`
    rather than dropping it."""
    if DATATYPE_URL + code in urls:
        return None
    ig = [u for u in urls if not u.startswith(DATATYPE_URL)]
    if not ig:
        return None
    if len(ig) == 1:
        sd = LOAD(ig[0])
        # a resource profile on a resource-typed element (a Bundle entry's
        # `resource`) is the slicing's business, not a datatype's
        if sd and sd.get("kind") == "resource":
            return None
    return " ".join(sorted(dict.fromkeys(ig)))


def datatype_profiles_of(e, ig=True):
    if LOAD is None:
        return ()
    sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
    from gen_typemap import datatype_profile_whole  # noqa: E402
    out = []
    for t in e.get("type", []):
        code = t.get("code")
        urls = [prof.split("|")[0] for prof in t.get("profile", [])]
        if ig and code != "Extension" and code in DATATYPE_CODES and code not in ("Resource", "DomainResource"):
            own = ig_datatype_profile(code, urls)
            if own:
                out.append((code, own))
        for prof in t.get("profile", []):
            url = prof.split("|")[0]
            if code == "Extension" or not url.startswith(DATATYPE_URL):
                continue
            sd = LOAD(url)
            if not sd or sd.get("derivation") != "constraint" or sd.get("kind") != "complex-type" or sd.get("type") == "Extension":
                continue
            if not datatype_profile_whole(sd):
                sys.exit(f"{e.get('id')}: base datatype profile {url} cannot be applied whole")
            base_path = (e.get("base") or {}).get("path", "")
            if (code, url) in base_type_profiles(base_path):
                continue
            out.append((code, url))
    return tuple(dict.fromkeys(out))


def base_type_profiles(base_path):
    """`(type code, profile url)` the base definition puts on `base_path`."""
    if base_path not in BASE_ELEMENT_TYPE_PROFILES:
        found = set()
        sd = LOAD(DATATYPE_URL + base_path.split(".")[0]) if base_path else None
        for be in ((sd or {}).get("snapshot") or {}).get("element", []):
            if be.get("path") == base_path:
                for t in be.get("type", []):
                    for prof in t.get("profile", []):
                        found.add((t.get("code"), prof.split("|")[0]))
        BASE_ELEMENT_TYPE_PROFILES[base_path] = found
    return BASE_ELEMENT_TYPE_PROFILES[base_path]


def binding_of(e):
    """`(value_set, kind)` for a required binding on a coded element; the kind
    says how the engine reads the instance (`code` / `Coding` / `CodeableConcept`)."""
    binding = e.get("binding") or {}
    if binding.get("strength") != "required" or not binding.get("valueSet"):
        return None
    base = (e.get("base") or {}).get("path", "")
    if DATATYPE_BINDINGS.get(base) == binding["valueSet"].split("|")[0]:
        return None
    types = [t.get("code") for t in e.get("type", [])]
    for kind in ("code", "Coding", "CodeableConcept"):
        if kind in types:
            return (binding["valueSet"], kind)
    return None


@dataclass
class Rule:
    """What the engine enforces on one element path."""
    min: int = 0
    max: int | None = None      # None = unbounded
    fixed: str | None = None
    binding: tuple | None = None
    types: tuple = ()               # a choice element's allowed types
    patterns: tuple = ()            # a pattern / fixed object: [(anchor, [(rel, value)])] every instance must carry
    datatype_profiles: tuple = ()   # [(type code, base datatype profile url)] the base does not already name here

    @staticmethod
    def of(e, ig=True):
        mx = e.get("max")
        # a choice element's allowed types (the profile's list, which the
        # snapshot narrows from the base); a type slice element carries none
        types = ()
        if e.get("path", "").endswith("[x]") and ":" not in e.get("id", "").rsplit(".", 1)[-1]:
            types = tuple(dict.fromkeys(t["code"] for t in e.get("type", []) if t.get("code")))
        return Rule(
            min=e.get("min", 0) or 0,
            max=int(mx) if mx not in (None, "*") else None,
            fixed=scalar_fixed(e),
            binding=binding_of(e),
            types=types,
            datatype_profiles=datatype_profiles_of(e, ig=ig),
        )

    def enforceable(self):
        return (
            self.min >= 1
            or self.max is not None
            or self.fixed is not None
            or self.binding is not None
            or bool(self.types)
            or bool(self.patterns)
            or bool(self.datatype_profiles)
        )

    def merge(self, other):
        """Tighten with another rule on the same path (the stricter of each)."""
        self.min = max(self.min, other.min)
        if other.max is not None:
            self.max = other.max if self.max is None else min(self.max, other.max)
        if other.fixed is not None:
            self.fixed = other.fixed
        if other.binding:
            self.binding = other.binding
        if other.types:
            self.types = other.types
        if other.patterns:
            self.patterns = tuple(dict.fromkeys(self.patterns + other.patterns))
        if other.datatype_profiles:
            self.datatype_profiles = tuple(dict.fromkeys(self.datatype_profiles + other.datatype_profiles))


@dataclass
class SliceSpec:
    min: int = 0
    max: int | None = None
    type: str | None = None
    profile: str | None = None
    subs: dict = field(default_factory=dict)       # relative path -> Rule
    deep: dict = field(default_factory=dict)       # relative path -> [scalar fixed in a nested slice]
    objpat: dict = field(default_factory=dict)     # relative path ("" = the slice itself) -> pattern object
    invariants: list = field(default_factory=list) # (rel path or "", key, severity, human, expr, types)
    sub_profiles: dict = field(default_factory=dict)  # relative path -> [profile urls] (a Bundle entry's resource)
    sub_types: dict = field(default_factory=dict)      # relative path -> resource type code, when the element's type IS a resource type (a Bundle entry's `resource` typed `Consent`)
    target_profiles: list = field(default_factory=list)  # a Reference slice's targetProfile urls (for `resolve()` discriminators)
    slicings: dict = field(default_factory=dict)   # relative path -> SlicingSpec (a slicing inside this slice)
    compiled_slicings: list = field(default_factory=list)  # [(rel path, closed, [(name, SliceSpec, discs)])]


@dataclass
class SlicingSpec:
    closed: bool = False
    disc: list = field(default_factory=list)       # [(type, path)]
    slices: dict = field(default_factory=dict)     # name -> SliceSpec


def choice_key(sliced_path, type_code):
    """`Observation.value[x]` + `Quantity` → `valueQuantity`."""
    base = sliced_path.rsplit(".", 1)[-1].removesuffix("[x]")
    return base + type_code[0].upper() + type_code[1:]


def pattern_groups(obj, anchor="", rel=""):
    """The scalar leaves of a pattern / fixed object, grouped by the innermost
    repeating element each sits in: `(here, groups)` where `here` is this
    level's own leaves and `groups` is `[(anchor, [(rel, value)])]` for every
    array element below. A pattern `{coding: [{system: S, code: C}]}` means
    "some coding carries BOTH S and C" — one group anchored at `coding` — not
    two independent conditions."""
    here, groups = [], []
    if isinstance(obj, dict):
        for k, v in obj.items():
            sub = f"{rel}.{k}" if rel else k
            if isinstance(v, list):
                list_anchor = f"{anchor}.{sub}" if anchor else sub
                for item in v:
                    h, g = pattern_groups(item, list_anchor, "")
                    if h:
                        groups.append((list_anchor, h))
                    groups += g
            else:
                h, g = pattern_groups(v, anchor, sub)
                here += h
                groups += g
    elif isinstance(obj, SCALAR) and not isinstance(obj, bool):
        here.append((rel, str(obj)))
    return here, groups


def groups_of(obj, base=""):
    """All groups of a pattern object placed at `base` (relative to `$this`):
    the root-level leaves as one group anchored at `base`, plus the array
    groups below it."""
    here, groups = pattern_groups(obj)
    out = [(base, here)] if here else []
    for anchor, pairs in groups:
        out.append((f"{base}.{anchor}" if base else anchor, pairs))
    return out


# Complex datatypes (uppercase, not resources) a sub-element may be typed as.
DATATYPE_CODES = {
    "BackboneElement", "Element", "Extension", "Narrative", "Meta", "Reference", "Identifier", "HumanName", "Address",
    "ContactPoint", "CodeableConcept", "Coding", "Quantity", "SimpleQuantity", "Age", "Duration", "Count", "Distance",
    "Money", "MoneyQuantity", "Period", "Range", "Ratio", "Timing", "Dosage", "Attachment", "Annotation", "Signature",
    "SampledData", "ContactDetail", "Contributor", "DataRequirement", "Expression", "ParameterDefinition",
    "RelatedArtifact", "TriggerDefinition", "UsageContext", "ElementDefinition", "MarketingStatus", "Population",
    "ProdCharacteristic", "ProductShelfLife", "SubstanceAmount", "Resource", "DomainResource",
}


def profile_binding(ref, dpath):
    """`(value_set, kind)` when an external profile binds (`required`) the
    element at `dpath` — an Identifier profile whose `type` is bound rather
    than patterned (AU Base's DVA number): membership discriminates."""
    if not ref:
        return None
    want = f"{ref.get('type')}.{dpath}"
    for e in (ref.get("snapshot") or {}).get("element", []):
        if ":" not in e.get("id", "") and e.get("path") == want:
            return binding_of(e)
    return None


def profile_discriminators(ref, dpath):
    """What an external profile fixes at `dpath` (relative to its root type):
    its pattern/fixed object as groups (see `pattern_groups`), plus scalar
    fixeds on `dpath`'s children. These become the slice's discriminators."""
    if not ref:
        return []
    root = ref.get("type")
    want = f"{root}.{dpath}"
    groups = []
    for e in (ref.get("snapshot") or {}).get("element", []):
        p, eid = e.get("path", ""), e.get("id", "")
        if ":" in eid:
            continue
        if p == want:
            obj = object_fixed(e)
            if obj is not None:
                groups += groups_of(obj, dpath)
            fx = scalar_fixed(e)
            if fx is not None:
                groups.append(("", [(dpath, fx)]))
        elif p.startswith(want + "."):
            fx = scalar_fixed(e)
            if fx is not None:
                groups.append(("", [(p[len(root) + 1:], fx)]))
    seen, out = set(), []
    for g in groups:
        key = (g[0], tuple(g[1]))
        if key not in seen:
            seen.add(key)
            out.append(g)
    return out


def group_discriminators(groups):
    """Discriminator tuples for pattern groups: a lone leaf is a plain value
    check; two or more leaves in one group must be matched by ONE instance of
    the group's anchor element."""
    out = []
    for anchor, pairs in groups:
        base = "$this" + (f".{anchor}" if anchor else "")
        if len(pairs) == 1:
            rel, v = pairs[0]
            out.append(("value", base + (f".{rel}" if rel else ""), v))
        else:
            out.append(("pattern", base, tuple(pairs)))
    return out


# The base datatypes whose own invariants the engine's shape walk evaluates
# on every object of the type (`typemap::DATATYPE_INVARIANTS`): a snapshot
# that restates one (UK Core expands `Patient.telecom` with cpt-2) must not
# have it compiled a second time.
DATATYPE_URL = "http://hl7.org/fhir/StructureDefinition/"


def is_datatype_source(source, own_type):
    if not source.startswith(DATATYPE_URL):
        return False
    name = source[len(DATATYPE_URL):]
    return name != own_type and name in DATATYPE_CODES and name not in ("Element", "Extension", "BackboneElement", "Resource", "DomainResource")


def invariants_of(sd):
    """(path, key, severity, human, expression, types) for every constraint on
    a non-sliced element, including the root. Slice-scoped constraints are
    left out: evaluated on every instance of the path they would over-apply."""
    out, seen = [], set()
    for e in (sd.get("snapshot") or {}).get("element", []):
        if ":" in e.get("id", ""):
            continue
        path = e.get("path", "")
        for c in e.get("constraint", []):
            key, expr = c.get("key"), c.get("expression")
            if not key or not expr or key in STRUCTURAL_INVARIANTS or (path, key) in seen:
                continue
            # a datatype's own invariant, restated where a snapshot expanded
            # the type (`source` names the datatype): the shape walk evaluates
            # those on every object of the type, profile or none
            if is_datatype_source(c.get("source", ""), sd.get("type")):
                continue
            seen.add((path, key))
            # The element's type code(s): what `$this is dateTime` resolves
            # against, and — for a choice `[x]` — which concrete keys the
            # engine enumerates. The root's type is the resource itself.
            types = [sd.get("type")] if "." not in path else [t["code"] for t in e.get("type", []) if t.get("code")]
            out.append((path, key, c.get("severity", "error"), c.get("human", ""), expr, types))
    return out


def slice_invariants(e, rel):
    """The constraints declared on a slice element (US Core's NPI / CLIA
    checks), scoped to that slice's instances — never to the whole path."""
    out = []
    for c in e.get("constraint", []):
        key, expr = c.get("key"), c.get("expression")
        if not key or not expr or key in STRUCTURAL_INVARIANTS:
            continue
        # a constraint the base spec's own types carry (`source` names the
        # base StructureDefinition) is the unsliced element's business
        if c.get("source", "").startswith("http://hl7.org/fhir/StructureDefinition/"):
            continue
        if is_datatype_source(c.get("source", ""), None):
            continue
        types = [t["code"] for t in e.get("type", []) if t.get("code")]
        out.append((rel, key, c.get("severity", "error"), c.get("human", ""), expr, types))
    return out


def must_support_of(sd):
    """Paths of plain (unsliced) elements flagged mustSupport. Not a validation
    rule — validators don't check it — but a client conforming to the IG is
    expected to populate them, so the engine can report gaps as information."""
    return sorted(
        e["path"]
        for e in (sd.get("snapshot") or {}).get("element", [])
        if "." in e.get("path", "") and ":" not in e.get("id", "") and e.get("mustSupport")
    )


# --- lowering: the fixed skeleton and the variable slots ------------------------

# Types the engine knows how to coerce a shorthand into; anything else the
# host supplies as a JSON object of the right shape.
SLOT_TYPES = {
    "boolean", "integer", "positiveInt", "unsignedInt", "decimal", "string", "code", "id", "markdown",
    "uri", "url", "canonical", "oid", "uuid", "date", "dateTime", "instant", "time", "base64Binary",
    "Reference", "Quantity", "SimpleQuantity", "Age", "Duration", "Count", "Distance", "CodeableConcept",
    "Coding", "Period", "Identifier", "HumanName", "Address", "ContactPoint", "Attachment", "Annotation",
    "Range", "Ratio", "Timing", "Dosage", "Narrative", "Money", "Signature", "SampledData", "ContactDetail",
    "Contributor", "DataRequirement", "Expression", "ParameterDefinition", "RelatedArtifact", "TriggerDefinition",
    "UsageContext", "Meta",
}
SKIP_SLOTS = {"id", "meta", "implicitRules", "language", "text", "contained", "modifierExtension"}


def labelled(eid):
    """`Observation.component:SystolicBP.code.coding:SBPCode.code` →
    `component:SystolicBP.code.coding:SBPCode.code` (resource-relative, labels kept)."""
    return eid.split(".", 1)[1] if "." in eid else ""


def concrete_choice(e):
    """`value[x]` with exactly one type → its concrete key (`valueQuantity`)."""
    last = e.get("path", "").rsplit(".", 1)[-1]
    if not last.endswith("[x]"):
        return None
    types = [t.get("code") for t in e.get("type", []) if t.get("code")]
    if len(types) != 1:
        return None
    return last[:-3] + types[0][0].upper() + types[0][1:]


def with_concrete(label_path, elements_by_id, eid):
    """Rewrite each `[x]` segment of a labelled path to its concrete key: a
    type slice (`value[x]:valueQuantity`) becomes just `valueQuantity`; an
    unsliced single-typed choice (`component:SystolicBP.value[x]` typed
    Quantity) becomes `valueQuantity` too."""
    parts = label_path.split(".")
    prefix_ids = eid.split(".")
    out = []
    for i, seg in enumerate(parts):
        stem, _, label = seg.partition(":")
        if stem.endswith("[x]"):
            base = stem[:-3]
            if label and label.startswith(base):
                seg = label                              # a type slice: the label IS the key
            else:
                e = elements_by_id.get(".".join(prefix_ids[: i + 2]))
                key = concrete_choice(e) if e else None
                if key:
                    seg = key + (":" + label if label else "")
        out.append(seg)
    return ".".join(out)


def unlabelled(lp):
    return ".".join(seg.split(":")[0] for seg in lp.split("."))


def lowering_of(sd, load=None):
    """(fixed, slices, slots) — see `compiled::Lowering`."""
    els = (sd.get("snapshot") or {}).get("element", [])
    by_id = {e.get("id", ""): e for e in els}
    by_path = {e.get("path", "") for e in els if ":" not in e.get("id", "")}
    fixed, slices, slots = [], [], []
    has_fixed_below = set()   # labelled paths that have a fixed leaf beneath them
    fixed_decl_sites = []     # the elements fixed / pattern values are declared on (for gates)

    for e in els:
        eid, path = e.get("id", ""), e.get("path", "")
        if "." not in path:
            continue
        lp = with_concrete(labelled(eid), by_id, eid)
        # a slice element itself (a type slice keeps its place in the list under
        # its concrete key, so the engine knows it is optional)
        last_seg = eid.rsplit(".", 1)[-1]
        if ":" in last_seg:
            slices.append((lp, e.get("min", 0) or 0))
            # an extension slice is identified by its URL; an inherited profile fixes leaves of its own
            types = e.get("type", [])
            prof = (types[0].get("profile") or [None])[0] if types else None
            if prof and types[0].get("code") == "Extension":
                fixed.append((lp + ".url", prof.split("|")[0]))
            elif prof and load:
                ref = load(prof)
                if ref:
                    root = ref.get("type")
                    for re_ in (ref.get("snapshot") or {}).get("element", []):
                        if ":" in re_.get("id", ""):
                            continue
                        rel = re_.get("path", "")[len(root) + 1:]
                        if not rel:
                            continue
                        fx = scalar_fixed(re_)
                        if fx is not None:
                            fixed.append((lp + "." + rel, fx))
                        obj = object_fixed(re_)
                        if obj is not None:
                            for anchor, pairs in groups_of(obj, rel):
                                for sub, v in pairs:
                                    fixed.append((lp + "." + anchor + ("." + sub if sub else ""), v))
        fx = scalar_fixed(e)
        if fx is not None:
            fixed.append((lp, fx))
            fixed_decl_sites.append(lp)
        obj = object_fixed(e)
        if obj is not None:
            fixed_decl_sites.append(lp)
            for anchor, pairs in groups_of(obj, ""):
                for sub, v in pairs:
                    fixed.append((lp + ("." + anchor if anchor else "") + ("." + sub if sub else ""), v))

    # A fixed leaf suppresses its ancestors as slots — but only when it is
    # reached without an optional slice: a required MRN is still an input
    # even though the optional `identifier:ihi` slice fixes a system.
    required_slices = {lp for lp, mn in slices if mn >= 1}
    optional_slices = {lp for lp, mn in slices if mn == 0}

    def under_optional_slice(lp):
        parts = lp.split(".")
        return any(".".join(parts[:i]) in optional_slices for i in range(1, len(parts)))

    for lp, _ in fixed:
        if under_optional_slice(lp):
            continue
        for path_form in (lp, unlabelled(lp)):
            parts = path_form.split(".")
            for i in range(1, len(parts)):
                has_fixed_below.add(".".join(parts[:i]))
    sliced = {e.get("path", "") for e in els if "slicing" in e}
    type_of = {}
    for e in els:
        types = [t.get("code") for t in e.get("type", []) if t.get("code")]
        if types and "." in e.get("path", ""):
            type_of[with_concrete(labelled(e["id"]), by_id, e["id"])] = types[0]
    QUANTITY = {"Quantity", "SimpleQuantity", "Age", "Duration", "Count", "Distance", "MoneyQuantity"}
    DATATYPE_CONTAINERS = SLOT_TYPES - {"Quantity", "SimpleQuantity", "Age", "Duration", "Count", "Distance"}
    unsliced_backbones = {
        with_concrete(labelled(e["id"]), by_id, e["id"])
        for e in els
        if [t.get("code") for t in e.get("type", [])] == ["BackboneElement"] and e.get("path") not in sliced
        and ":" not in labelled(e["id"]).rsplit(".", 1)[-1]
    }
    slot_paths = set()
    optional_inputs = []

    # elements the profile's own invariants reach (`value.exists() or
    # dataAbsentReason.exists() …`): optional on their own, but one of them
    # has to be there, so each is an input
    reached = set()
    for e in els:
        base = e.get("path", "")
        for c in e.get("constraint", []):
            src = (c.get("source") or "").split("|")[0]
            if src and src != sd.get("url"):
                continue
            for name in re.findall(r"(?<![\w.$%'])([a-z][A-Za-z0-9]*)(?![\w(])", c.get("expression", "")):
                child = base + "." + name
                if child in by_path or child + "[x]" in by_path:
                    reached.add(child.split(".", 1)[1] + ("[x]" if child + "[x]" in by_path else ""))

    def add_slot(lp, ty, choices, mn, mx, ms):
        if lp not in slot_paths:
            slot_paths.add(lp)
            slots.append({"path": lp, "ty": ty, "choices": choices, "min": mn, "max": mx, "ms": ms})

    for e in els:
        eid, path = e.get("id", ""), e.get("path", "")
        if "." not in path:
            continue
        lp = with_concrete(labelled(eid), by_id, eid)
        first = lp.split(".")[0].split(":")[0]
        if first in SKIP_SLOTS or first == "extension" and ":" not in lp:
            continue
        # a sliced container that asks for more instances than its required
        # slices supply (BALP's disclosure: `entity` 2..* with one required
        # `patient` slice): the rest are plain inputs, whatever its slices fix
        own_slices = [m for (sp, m) in slices if sp.startswith(lp + ":") and "." not in sp[len(lp) + 1:]] if path in sliced else []
        # the element's own fixed leaves (a pattern coding on `code.coding`
        # beside a LOINC slice) supply an instance too
        own_fixed = 1 if any(fp.rpartition(".")[0] == lp for fp, _ in fixed) else 0
        spare_container = bool(own_slices) and (e.get("min", 0) or 0) > sum(own_slices) + own_fixed
        if scalar_fixed(e) is not None or object_fixed(e) is not None:
            continue
        if e.get("max") == "0":
            continue
        types = [t.get("code") for t in e.get("type", []) if t.get("code")]
        # A resource's named top-level extension slice has a whole
        # Extension input when the profile supplies its URL. This includes
        # required slices, before the ordinary fixed-child suppression.
        # Descendant slots remain valid alternative inputs for lower.
        # Lift returns the whole object once, including its descendants.
        if (sd.get("kind") == "resource" and path == sd["type"] + ".extension"
                and e.get("sliceName") and types == ["Extension"]
                and any(fp == lp + ".url" for fp, _ in fixed)):
            add_slot(lp, "Extension", (), e.get("min", 0),
                     None if e["max"] == "*" else int(e["max"]), bool(e.get("mustSupport")))
            continue
        # a labelled path is judged by its own slice's fixed leaves; the
        # unlabelled form only suppresses a plain element (a fixed
        # `entity:patient.role` must not hide `entity:data.role`)
        if (lp in has_fixed_below or (lp == unlabelled(lp) and unlabelled(lp) in has_fixed_below)) and not spare_container:
            continue
        if not types or types[0] in ("Element", "Extension"):
            continue
        parts = lp.split(".")
        ancestors = [".".join(parts[:i]) for i in range(1, len(parts))]
        # beneath an unsliced group: the group is the slot (or nothing), never its parts
        if any(a in unsliced_backbones for a in ancestors):
            continue
        # a plain child of a sliced element: reached through the slices, not here
        if any(".".join(unlabelled(a).split(".")) in {p.split(".", 1)[1] for p in sliced} and ":" not in a.rsplit(".", 1)[-1] for a in ancestors):
            continue
        # a type slice the profile forbids (value[x]:valueQuantity 0..0) is not an input
        if any(lp == with_concrete(labelled(o["id"]), by_id, o["id"]) and o.get("max") == "0" for o in els if ":" in o.get("id", "")):
            continue
        if types[0] == "BackboneElement" and ":" in lp.rsplit(".", 1)[-1]:
            continue
        if path in sliced:
            # a sliced container: reached through its slices — unless none of
            # them is required, in which case the container is the input
            # (Provenance.agent with optional author / transmitter slices)
            # A top-level container (`category`, `subtype`) stays an input even
            # so: its slices' fixed leaves may sit behind an optional gate
            # (`category:us-core.coding`), and the whole element the host gives
            # is what reaches them. A nested one (`code.coding`) is reached
            # through its slices alone.
            if "." in lp and any(m >= 1 for m in own_slices) and not spare_container:
                continue
        required = (e.get("min", 0) or 0) >= 1
        ms = bool(e.get("mustSupport"))
        # a base definition (the spec's own AuditEvent, Provenance) fixes
        # nothing: every element is the host's to give
        is_base = sd.get("derivation") != "constraint"
        # Optional whole record elements are host data in every guide.
        # An array with only optional slices (e.g. identifiers) also
        # needs a whole slot for repeated instances. Observation retains
        # its specialised measurement slots and named export extras.
        record = (sd.get("kind") == "resource" and sd.get("type") != "Observation"
                  and "." not in lp and ":" not in lp
                  and (path not in sliced or (own_slices and not any(own_slices))))
        ordinary = required or ms or is_base or unlabelled(lp) in reached
        if not (ordinary or record):
            continue
        mx = e.get("max")
        mx = int(mx) if mx not in (None, "*") else None
        # a part of a datatype (telecom.system): the datatype is the slot
        holder = next((a for a in ancestors if type_of.get(a) in DATATYPE_CONTAINERS and a not in has_fixed_below and unlabelled(a) not in has_fixed_below), None)
        if holder:
            he = by_id.get(sd["type"] + "." + holder.replace(":", ":")) or {}
            hmx = None
            add_slot(holder, type_of[holder], (), 0, hmx, True)
            continue
        last = path.rsplit(".", 1)[-1]
        if last.endswith("[x]") and len(types) > 1:
            choices = tuple(last[:-3] + t[0].upper() + t[1:] for t in types)
            ty = "choice"
        else:
            choices = ()
            ty = types[0]
        if ty != "choice" and ty not in SLOT_TYPES and ty != "BackboneElement":
            continue
        if ordinary:
            add_slot(lp, ty, choices, e.get("min", 0) or 0, mx, ms)
        else:
            optional_inputs.append((lp, ty, choices, 0, mx, False))

    # A required or MustSupport child may already have registered the
    # composite (Patient.telecom) with its support flag. Keep that slot.
    for args in optional_inputs:
        add_slot(*args)

    # a Quantity the profile fixes the unit of (system + code) still needs its number
    for lp, _ in list(fixed):
        parent, _, leaf = lp.rpartition(".")
        if leaf in ("system", "code") and type_of.get(parent) in QUANTITY and parent + ".value" not in slot_paths:
            if under_optional_slice(parent):
                continue
            add_slot(parent + ".value", "decimal", (), 1, 1, True)
            add_slot(parent + ".unit", "string", (), 0, 1, True)
    # …and its `unit` is optional: lowering writes the fixed UCUM code as the
    # unit when the host gives none (the profile's own content), so the slot
    # says 0 even where the profile requires the element
    fixed_codes = {lp.rpartition(".")[0] for lp, _ in fixed if lp.endswith(".code")}
    for slot in slots:
        parent, _, leaf = slot["path"].rpartition(".")
        if leaf == "unit" and parent in fixed_codes and type_of.get(parent) in QUANTITY:
            slot["min"] = 0
    # gates: an optional element (min 0) on the way to a fixed leaf — the leaf
    # applies only when an input reaches into it (component:SystolicBP
    # .valueQuantity stays absent when the host gives a dataAbsentReason)
    min_of = {}
    for e in els:
        if "." in e.get("path", ""):
            min_of[with_concrete(labelled(e["id"]), by_id, e["id"])] = e.get("min", 0) or 0
    gate_paths = {p for p, _ in slices}
    for decl in fixed_decl_sites:
        parts = decl.split(".")
        for i in range(1, len(parts) + 1):
            pre = ".".join(parts[:i])
            if pre not in gate_paths and min_of.get(pre) == 0:
                slices.append((pre, 0))
                gate_paths.add(pre)
    # dedupe fixed (an inherited leaf may repeat)
    seen, uniq = set(), []
    for f in fixed:
        if f not in seen:
            seen.add(f)
            uniq.append(f)
    return uniq, slices, slots


# --- collect, then resolve ------------------------------------------------------

@dataclass
class Compiled:
    resource_type: str
    elements: dict                 # path -> Rule
    slicings: list                 # [(sliced path, closed, [(name, SliceSpec, [discriminator tuples])])]
    deferred: list                 # [(reason, element id)]


def slice_walk(eid):
    """`A.b:x.c:y.d` → (`A.b`, [("x", "c"), ("y", "d")]): the sliced element,
    then for each nesting level the slice name and the path that continues
    under it — the last continuation is a sub-element of the innermost
    slice (or empty when the element IS that slice)."""
    head, *pieces = eid.split(":")
    levels = []
    for piece in pieces:
        name, _, rest = piece.partition(".")
        levels.append((name, rest))
    return head, levels


def collect(sd):
    """One pass over the snapshot: element rules, and every slicing with its
    slices' cardinality, type, profile, sub-rules, nested-slice fixeds and
    object patterns — everything discriminator resolution needs. Slices nest
    to any depth (`medication[x]:cc.coding:amt.extension:class`)."""
    elements, slicings, deferred = {}, {}, []

    def descend(head, levels):
        """The SliceSpec the last level names, and the SlicingSpec it sits in,
        recording nothing but the structure; `None` when a level's
        continuation is not a sliced element on the way down."""
        sg = slicings.setdefault(head, SlicingSpec())
        sl = None
        for i, (name, rest) in enumerate(levels):
            sl = sg.slices.setdefault(name, SliceSpec())
            if i + 1 < len(levels):
                sg = sl.slicings.setdefault(rest, SlicingSpec())
        return sg, sl

    def slice_element(sl, e):
        types = e.get("type", [])
        # an IG datatype profile on the slice's own type is the slice's
        # `profile`, applied by the engine through the registry: not twice
        rule = Rule.of(e, ig=False)
        sl.min, sl.max = rule.min, rule.max
        sl.type = types[0].get("code") if types else None
        sl.profile = (types[0].get("profile") or [None])[0] if types else None
        sl.target_profiles = [p.split("|")[0] for t in types for p in t.get("targetProfile", [])]
        obj = object_fixed(e)
        if obj is not None:
            sl.objpat[""] = obj      # what a `pattern $this` discriminator resolves to
            sl.subs.setdefault("", Rule()).patterns = tuple((a, tuple(p)) for a, p in groups_of(obj))
        # a required binding on the slice itself: what a `value` /
        # `pattern $this` discriminator resolves to when nothing is fixed
        # (AU Core's AMT / PBS codings, US Core's category slices)
        if rule.binding:
            sl.subs.setdefault("", Rule()).binding = rule.binding
        # a base datatype profile on the slice's own type (a `value[x]:valueQuantity`
        # slice typed SimpleQuantity): applied to the slice's instances
        if rule.datatype_profiles:
            sl.subs.setdefault("", Rule()).datatype_profiles = rule.datatype_profiles
        sl.invariants += slice_invariants(e, "")

    def sub_element(sl, e, rel, eid):
        sl.invariants += slice_invariants(e, rel)
        profs = [p.split("|")[0] for t in e.get("type", []) for p in t.get("profile", [])]
        if profs:
            sl.sub_profiles[rel] = profs
        else:
            codes = [t.get("code") for t in e.get("type", []) if t.get("code")]
            if len(codes) == 1 and codes[0] and codes[0][0].isupper() and codes[0] not in DATATYPE_CODES:
                sl.sub_types[rel] = codes[0]
        rule = Rule.of(e)
        obj = object_fixed(e)
        if obj is not None:
            sl.objpat[rel] = obj         # discriminable by, and enforced on the slice's instances
            rule.patterns = tuple((a, tuple(p)) for a, p in groups_of(obj))
        if rule.enforceable():
            sl.subs.setdefault(rel, Rule()).merge(rule)
        elif e.get("mustSupport"):
            deferred.append(("mustSupport only", eid))

    for e in (sd.get("snapshot") or {}).get("element", []):
        path, eid = e.get("path", ""), e.get("id", "")
        if "." not in path:
            continue
        if "slicing" in e:
            if ":" in eid:
                # a slicing declared inside a slice (`section:sectionProblems.entry`,
                # or deeper): the last level's continuation is the sliced element
                head, levels = slice_walk(eid)
                name, rest = levels[-1]
                _, sl = descend(head, levels)
                if rest:
                    nsg = sl.slicings.setdefault(rest, SlicingSpec())
                    nsg.closed = e["slicing"].get("rules") == "closed"
                    nsg.disc = [(d.get("type"), d.get("path")) for d in e["slicing"].get("discriminator", [])]
            else:
                sg = slicings.setdefault(path, SlicingSpec())
                sg.closed = e["slicing"].get("rules") == "closed"
                sg.disc = [(d.get("type"), d.get("path")) for d in e["slicing"].get("discriminator", [])]
        if ":" not in eid:
            # a plain element: a pattern / fixed object is what every instance must carry
            rule = Rule.of(e)
            obj = object_fixed(e)
            if obj is not None:
                rule.patterns = tuple((a, tuple(p)) for a, p in groups_of(obj))
            if rule.enforceable():
                elements.setdefault(path, Rule()).merge(rule)
            elif e.get("mustSupport") or (e.get("binding") or {}).get("strength") in ("required", "extensible"):
                deferred.append(("mustSupport / non-required binding only", eid))
            continue

        head, levels = slice_walk(eid)
        if not (path.startswith(head + ".") or (path == head and not levels[-1][1])):
            deferred.append(("sub-element outside its slice", eid))
            continue
        # a scalar fixed anywhere under a slice is what an OUTER slice's
        # `value` discriminator may resolve to (BP: component:SystolicBP is
        # discriminated by code.coding.code, whose value lives in
        # component:SystolicBP.code.coding:SBPCode.code) — recorded for every
        # enclosing slice, relative to its sliced element
        fixed = scalar_fixed(e)
        if fixed is not None and len(levels) > 1:
            sg = slicings.setdefault(head, SlicingSpec())
            sliced = head
            for i, (name, rest) in enumerate(levels[:-1]):
                outer = sg.slices.setdefault(name, SliceSpec())
                outer.deep.setdefault(path[len(sliced) + 1:], []).append(fixed)
                sliced = sliced + "." + rest
                sg = outer.slicings.setdefault(rest, SlicingSpec())
        sg, sl = descend(head, levels)
        name, rest = levels[-1]
        if not rest:
            slice_element(sl, e)
        else:
            sub_element(sl, e, rest, eid)
    return elements, slicings, deferred


def resolve_discriminators(sliced_path, sg, sl, load):
    """The slice's discriminator tuples, or None when one cannot be resolved
    from the snapshot (nothing is invented)."""
    discs = []
    if not sg.disc:
        return None
    for dtype, dpath in sg.disc:
        if dpath == "resolve()" and load:
            # a Reference slice discriminated by what it points at: the
            # target's type, or its conformance to a profile (base types
            # are not compiled, so they discriminate by type alone)
            sds = [(u, load(u)) for u in sl.target_profiles]
            if not sds or any(s is None for _, s in sds):
                return None
            if dtype == "type":
                discs.append(("resolved-type", sorted({s["type"] for _, s in sds})))
                continue
            if dtype == "profile":
                profs = [u for u, s in sds if s.get("derivation") == "constraint"]
                if profs:
                    discs.append(("resolved-profile", profs))
                elif not any(d[0] == "resolved-type" for d in discs):
                    discs.append(("resolved-type", sorted({s["type"] for _, s in sds})))
                continue
            return None
        if dtype == "type" and dpath == "$this":
            if not sl.type:
                return None
            discs.append(("type", choice_key(sliced_path, sl.type)))
            continue
        # a Bundle entry's `resource` typed as the resource itself (`Consent`,
        # `Device`): the type discriminates; a `profile` discriminator with no
        # profile named is the type's alone
        if dtype in ("type", "profile") and dpath in sl.sub_types and dpath not in sl.sub_profiles:
            rt = ("rtype", "$this." + dpath, sl.sub_types[dpath])
            if rt not in discs:
                discs.append(rt)
            continue
        if dtype in ("type", "profile") and dpath in sl.sub_profiles and load:
            # a Bundle entry's resource: its type, or conformance to its profile
            sds = [load(u) for u in sl.sub_profiles[dpath]]
            if dtype == "type":
                types = {s.get("type") for s in sds if s}
                if len(types) == 1 and all(sds):
                    discs.append(("rtype", "$this." + dpath, types.pop()))
                    continue
            elif len(sds) == 1 and sds[0]:
                discs.append(("profile", "$this." + dpath, sl.sub_profiles[dpath][0]))
                continue
            return None
        if dtype not in ("value", "pattern"):
            return None
        sub = sl.subs.get(dpath)
        val = sub.fixed if sub else None
        if val is None and sl.deep.get(dpath):
            val = sl.deep[dpath][0]      # first in snapshot order — the canonical coding
        if val is None and dpath == "url" and sl.profile:
            val = sl.profile             # an extension slice: its URL
        if val is None:
            key = "" if dpath == "$this" else dpath
            if sl.objpat.get(key):
                discs.extend(group_discriminators(groups_of(sl.objpat[key], key)))
                continue
        if val is None and sl.profile and load:
            groups = profile_discriminators(load(sl.profile), dpath)
            if groups:
                discs.extend(group_discriminators(groups))
                continue
        # nothing fixed, but a required binding at the discriminator path:
        # membership in the set is the discriminator (decided through the
        # terminology provider at run time; undecided is neither a match nor
        # a mismatch)
        if val is None:
            key = "" if dpath == "$this" else dpath
            bound = sl.subs.get(key)
            binding = bound.binding if bound else None
            at = key
            # the discriminator names a part of a bound coded element
            # (`coding.system` under a `coding` bound to v2-0074, or under a
            # CodeableConcept slice bound as a whole): the nearest bound
            # ancestor's membership decides
            if not binding:
                parent = key
                while "." in parent and not binding:
                    parent = parent.rsplit(".", 1)[0]
                    pb = sl.subs.get(parent)
                    if pb and pb.binding:
                        binding, at = pb.binding, parent
                if not binding and key:
                    pb = sl.subs.get("")
                    if pb and pb.binding:
                        binding, at = pb.binding, ""
            # the slice's own datatype profile binds it there
            if not binding and sl.profile and load:
                binding = profile_binding(load(sl.profile), dpath)
            if binding:
                vs, kind = binding
                discs.append(("member", "$this" if at == "" else "$this." + at, vs, kind))
                continue
        if val is None:
            return None
        discs.append(("value", "$this." + dpath, val))
    return discs


def build(sd, load=None):
    """`load(url)` resolves a referenced profile's StructureDefinition (or None)
    so a slice can be discriminated by, and inherit, an external profile."""
    elements, slicings, deferred = collect(sd)

    def compile_slicing(sliced_path, sg, label):
        emitted = []
        for name, sl in sg.slices.items():
            discs = resolve_discriminators(sliced_path, sg, sl, load)
            if discs is None:
                how = ", ".join(f"{t} on {pth}" for t, pth in sg.disc) or "no discriminator"
                deferred.append((f"undiscriminable slice ({how})", f"{label}:{name}"))
                continue
            for rel, nsg in sl.slicings.items():
                nested = compile_slicing(sliced_path + "." + rel, nsg, f"{label}:{name}.{rel}")
                if nested:
                    sl.compiled_slicings.append((rel, nsg.closed, nested))
            emitted.append((name, sl, discs))
        return emitted

    out_slicings = []
    for sliced_path, sg in slicings.items():
        emitted = compile_slicing(sliced_path, sg, sliced_path)
        if emitted:
            out_slicings.append((sliced_path, sg.closed, emitted))
    return Compiled(sd["type"], elements, out_slicings, deferred)


# --- emit ---------------------------------------------------------------------

def rs(s):
    return '"' + str(s).replace("\\", "\\\\").replace('"', '\\"') + '"'


def max_rs(mx):
    return f"Max::Bounded({mx})" if mx is not None else "Max::Star"


# Lists of strings shared across the generated profiles — a choice element's
# types, a slot's choice keys, an invariant's types — are interned into
# `generated/intern.rs`, one static per distinct list, and referenced by
# name: the same `value[x]` list is not repeated per profile.
INTERN: dict[tuple, str] = {}


def strs(seq):
    """Rust source for a `&[&str]`: inline when short, interned when shared."""
    seq = tuple(seq)
    if len(seq) < 2:
        return "&[" + ", ".join(rs(s) for s in seq) + "]"
    name = INTERN.setdefault(seq, f"S{len(INTERN)}")
    return f"super::intern::{name}"


def emit_intern():
    """The `intern.rs` source for every list registered so far."""
    out = ["//! @generated by tools/gen_all.py — do not edit by hand.", "//! String lists shared across the compiled profiles.", ""]
    for seq, name in sorted(INTERN.items(), key=lambda kv: int(kv[1][1:])):
        out.append(f"pub static {name}: &[&str] = &[" + ", ".join(rs(s) for s in seq) + "];")
    return "\n".join(out) + "\n"


def el_line(path, r, indent):
    fx = f"Some({rs(r.fixed)})" if r.fixed is not None else "None"
    if r.binding:
        vs, kind = r.binding
        bd = f"Some(Binding {{ value_set: {rs(vs)}, kind: BindingKind::{kind[0].upper() + kind[1:]} }})"
    else:
        bd = "None"
    ty = strs(r.types)
    pats = ", ".join(f"({rs(a)}, &[" + ", ".join(f"({rs(rel)}, {rs(v)})" for rel, v in pairs) + "])" for a, pairs in r.patterns)
    path = path[:-1] if path.endswith("$this.") else path
    return (
        " " * indent
        + f"ElementConstraint {{ path: {rs(path)}, min: {r.min}, max: {max_rs(r.max)}, fixed: {fx}, required_binding: {bd}, "
        f"types: {ty}, patterns: &[{pats}] }},"
    )


def emit_slicing(path, closed, slices, indent):
    """The lines of one `Slicing { … }` literal — its slices' nested slicings recursively."""
    pad = " " * indent
    out = [f"{pad}Slicing {{ path: {rs(path)}, closed: {str(closed).lower()}, slices: &["]
    for sname, sl, discs in slices:
        out.append(f"{pad}    Slice {{ name: {rs(sname)}, discriminators: &[")
        for d in discs:
            if d[0] == "type":
                out.append(f"{pad}        Discriminator::Type {{ key: {rs(d[1])} }},")
            elif d[0] == "pattern":
                pairs = ", ".join(f"({rs(rel)}, {rs(v)})" for rel, v in d[2])
                out.append(f"{pad}        Discriminator::Pattern {{ path: {rs(d[1])}, pairs: &[{pairs}] }},")
            elif d[0] == "rtype":
                out.append(f"{pad}        Discriminator::ResourceType {{ path: {rs(d[1])}, ty: {rs(d[2])} }},")
            elif d[0] == "profile":
                out.append(f"{pad}        Discriminator::Profile {{ path: {rs(d[1])}, url: {rs(d[2])} }},")
            elif d[0] == "resolved-type":
                out.append(f"{pad}        Discriminator::ResolvedType {{ types: {strs(d[1])} }},")
            elif d[0] == "resolved-profile":
                out.append(f"{pad}        Discriminator::ResolvedProfile {{ urls: {strs(d[1])} }},")
            elif d[0] == "member":
                kind = {"code": "Code", "Coding": "Coding", "CodeableConcept": "CodeableConcept"}[d[3]]
                out.append(
                    f"{pad}        Discriminator::Member {{ path: {rs(d[1])}, "
                    f"binding: Binding {{ value_set: {rs(d[2])}, kind: BindingKind::{kind} }} }},"
                )
            else:
                out.append(f"{pad}        Discriminator::Value {{ path: {rs(d[1])}, value: {rs(d[2])} }},")
        prof = f"Some({rs(sl.profile)})" if sl.profile else "None"
        out.append(f"{pad}    ], min: {sl.min}, max: {max_rs(sl.max)}, elements: &[")
        for rel in sorted(sl.subs):
            out.append(el_line("$this." + rel, sl.subs[rel], indent + 8))
        out.append(f"{pad}    ], invariants: &[")
        for rel, key, severity, human, expr, types in sl.invariants:
            sev = "InvariantSeverity::Error" if severity == "error" else "InvariantSeverity::Warning"
            ipath = "$this" if not rel else "$this." + rel
            out.append(
                f"{pad}        ProfileInvariant {{ path: {rs(ipath)}, key: {rs(key)}, severity: {sev}, "
                f"human: {rs(human)}, expression: {rs(expr)}, types: {strs(types)} }},"
            )
        out.append(f"{pad}    ], profiles: &[")
        for rel in sorted(sl.sub_profiles):
            out.append(f"{pad}        ({rs('$this.' + rel)}, {strs(sl.sub_profiles[rel])}),")
        out.append(f"{pad}    ], slicings: &[")
        for rel, nclosed, nslices in sl.compiled_slicings:
            out += emit_slicing("$this." + rel, nclosed, nslices, indent + 8)
        out.append(f"{pad}    ], profile: {prof} }},")
    out.append(f"{pad}] }},")
    return out


def context_applies_to_r4(cx):
    """A context the extensions package marks `version-specific-use`
    (startFhirVersion / endFhirVersion) counts only if R4 is in its range."""
    for e in cx.get("extension") or []:
        if e.get("url") != "http://hl7.org/fhir/StructureDefinition/version-specific-use":
            continue
        for part in e.get("extension") or []:
            v = part.get("valueCode") or ""
            major_minor = tuple(int(x) for x in v.split(".")[:2] if x.isdigit()) or (0, 0)
            if part.get("url") == "startFhirVersion" and major_minor > (4, 0):
                return False
            if part.get("url") == "endFhirVersion" and major_minor < (4, 0):
                return False
    return True


def references_of(sd):
    """Every unsliced Reference element with target profiles, as
    (absolute path, canonical urls without `|version`) — the base `Resource`
    alone names nothing to check and is left out."""
    out = []
    for e in (sd.get("snapshot") or {}).get("element", []):
        if ":" in e.get("id", "") or "." not in e.get("path", ""):
            continue
        targets = []
        for t in e.get("type", []):
            if t.get("code") == "Reference":
                targets += [u.split("|")[0] for u in t.get("targetProfile", [])]
        targets = [u for u in dict.fromkeys(targets) if not u.endswith("/StructureDefinition/Resource")]
        if targets:
            out.append((e["path"], targets))
    return out


def deferred_slices(deferred):
    """The deferred *slices* (not the mustSupport-only elements), as the
    runtime reports them: (the sliced element's absolute path with any outer
    slice labels, the slice name, why) — so a resource that reaches the
    element is told the slice was not checked."""
    out = []
    for reason, eid in deferred:
        if reason.startswith("undiscriminable slice"):
            element, name = eid.rsplit(":", 1)
            why = reason[len("undiscriminable slice "):].strip("()")
            out.append((element, name, f"its discriminator ({why}) is outside the compiler's support"))

    seen, uniq = set(), []
    for d in out:
        if d not in seen:
            seen.add(d)
            uniq.append(d)
    return uniq


def datatype_profile_rows(url, c):
    """`DATATYPE_ROWS` for one compiled profile: its elements', and every
    slice's sub-elements' (nested to any depth), each slice named by the label
    the engine reports it at (`Extension.extension:part`, `Outer:a.inner:b`)."""
    rows = []
    for path in sorted(c.elements):
        for code, u in c.elements[path].datatype_profiles:
            rows.append((url, "", path, code, u))

    def walk(sliced, slices, prefix):
        base = sliced if not prefix else f"{prefix}.{sliced[len('$this.'):] if sliced.startswith('$this.') else sliced}"
        for sname, sl, _ in slices:
            label = f"{base}:{sname}"
            for rel in sorted(sl.subs):
                path = "$this." + rel
                path = path[:-1] if path.endswith("$this.") else path
                for code, u in sl.subs[rel].datatype_profiles:
                    rows.append((url, label, path, code, u))
            for rel, _, nslices in sl.compiled_slicings:
                walk("$this." + rel, nslices, label)

    for sliced_path, _, slices in c.slicings:
        walk(sliced_path, slices, "")
    return rows


def over_base(sd, c, invariants, load):
    """What an IG datatype profile adds over its base datatype: the element
    rules the base definition does not already state, and the invariants
    whose keys it does not carry. Its snapshot restates the base (`cpt-2`,
    `Dosage.text` max 1), which the shape walk already holds every instance
    to; applied whole, each would be said twice where the reference
    validator says it once. Slicings are the profile's own."""
    base = load(DATATYPE_URL + sd["type"]) if load else None
    if not base:
        sys.exit(f"{sd.get('url')}: no base definition for {sd['type']}")
    base_rules, _, _ = collect(base)
    # a rule the differential states and the base does not (a snapshot also
    # expands a primitive's `id` / `value`, which the base never restates)
    said = {e.get("path") for e in (sd.get("differential") or {}).get("element", []) if ":" not in e.get("id", "")}
    c.elements = {p: r for p, r in c.elements.items() if p in said and base_rules.get(p) != r}
    base_keys = {key for _, key, *_ in invariants_of(base)}
    return [i for i in invariants if i[1] not in base_keys]


def emit(sd, provenance, load=None, differential=False):
    """The Rust source for the profile, and `(elements, slices, deferred)`
    counts. `differential`: an IG datatype profile applied where an element
    is held to it (gen_all.py) — only what it adds over its base."""
    global LOAD
    LOAD = load
    if load and not DATATYPE_BINDINGS:
        index_datatype_bindings(load)
    c = build(sd, load)
    DATATYPE_ROWS.extend(datatype_profile_rows(sd.get("url"), c))
    name = sd.get("title") or sd.get("name") or sd.get("id") or sd.get("url")
    invariants = invariants_of(sd)
    if differential:
        invariants = over_base(sd, c, invariants, load)
    n_slices = sum(len(s[2]) for s in c.slicings)
    out = [
        # the package list lives in mod.rs alone, so adding a guide does not
        # rewrite every generated file's header
        "//! @generated by tools/gen_profile.py from the pinned packages (see mod.rs) — do not edit by hand.",
        f"//! Profile: {name}  <{sd.get('url')}>",
        f"//! {len(c.elements)} element constraint(s), {n_slices} slice(s), {len(invariants)} invariant(s); "
        f"{len(c.deferred)} deferred (see gen_profile.py).",
        "",
        "use crate::compiled::*;",
        "",
        "pub static PROFILE: CompiledProfile = CompiledProfile {",
        f"    url: {rs(sd.get('url'))},",
        f"    base: {'Some(' + rs(sd['baseDefinition'].split('|')[0]) + ')' if sd.get('baseDefinition') else 'None'},",
        f"    name: {rs(name)},",
        f"    resource_type: {rs(c.resource_type)},",
        "    elements: &[",
    ]
    for path in sorted(c.elements):
        out.append(el_line(path, c.elements[path], 8))
    out += ["    ],", "    slicings: &["]
    for sliced_path, closed, slices in c.slicings:
        out += emit_slicing(sliced_path, closed, slices, 8)
    out += ["    ],", "    invariants: &["]
    for path, key, severity, human, expr, types in invariants:
        sev = "InvariantSeverity::Error" if severity == "error" else "InvariantSeverity::Warning"
        out.append(
            f"        ProfileInvariant {{ path: {rs(path)}, key: {rs(key)}, severity: {sev}, "
            f"human: {rs(human)}, expression: {rs(expr)}, types: {strs(types)} }},"
        )
    out += ["    ],", "    lowering: &LOWERING,", "    must_support: &["]
    for path in must_support_of(sd):
        out.append(f"        {rs(path)},")
    out += ["    ],", "    contexts: &["]
    contexts = [(cx["type"], cx["expression"]) for cx in sd.get("context") or [] if cx.get("type") and cx.get("expression") and context_applies_to_r4(cx)]
    # `regex` is defined on ElementDefinition and used, by the spec itself, on
    # ElementDefinition.type; the reference validator accepts either place
    # (FHIR-13328), and so do we
    if sd.get("url") == "http://hl7.org/fhir/StructureDefinition/regex":
        for extra in ("ElementDefinition", "ElementDefinition.type"):
            if ("element", extra) not in contexts:
                contexts.append(("element", extra))
    for kind, expr in contexts:
        out.append(f"        ({rs(kind)}, {rs(expr)}),")
    out += ["    ],", "    references: &["]
    for path, targets in references_of(sd):
        out.append(f"        ({rs(path)}, {strs(targets)}),")
    out += ["    ],", "    deferred: &["]
    for element, name, why in deferred_slices(c.deferred):
        out.append(f"        ({rs(element)}, {rs(name)}, {rs(why)}),")
    out += ["    ],", "};", ""]
    fixed, slices, slots = lowering_of(sd, load)
    out += ["/// How to build a resource for this profile (see `compiled::Lowering`).", "pub static LOWERING: Lowering = Lowering {", "    fixed: &["]
    out += [f"        ({rs(p)}, {rs(v)})," for p, v in fixed]
    out += ["    ],", "    slices: &["]
    out += [f"        ({rs(p)}, {m})," for p, m in slices]
    out += ["    ],", "    slots: &["]
    for sl in slots:
        out.append(
            f"        Slot {{ path: {rs(sl['path'])}, ty: {rs(sl['ty'])}, choices: {strs(sl['choices'])}, min: {sl['min']}, "
            f"max: {max_rs(sl['max'])}, must_support: {str(sl['ms']).lower()} }},"
        )
    out += ["    ],", "};", ""]
    return "\n".join(out), (len(c.elements), n_slices, len(c.deferred))


def main():
    sd_path, out_path, provenance = sys.argv[1], sys.argv[2], sys.argv[3]
    sd = json.load(open(sd_path))
    os.makedirs(os.path.dirname(out_path), exist_ok=True)
    text, (ne, ns, nd) = emit(sd, provenance)
    with open(out_path, "w") as f:
        f.write(text)
    print(f"wrote {out_path}: {ne} elements + {ns} slices enforced, {nd} deferred")


if __name__ == "__main__":
    main()
