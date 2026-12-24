"""The demographic generator accepts only complete, reviewed source lists."""
import json
from pathlib import Path
import tempfile
import unittest

from gen_valuesets import demographics


class DemographicExpansions(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.write("package.json", {"name": "us.nlm.vsac", "version": "0.11.0"})
        oid = "http://cts.nlm.nih.gov/fhir/ValueSet/"
        null = "http://terminology.hl7.org/CodeSystem/v3-NullFlavor"
        cdc = "urn:oid:2.16.840.1.113883.6.238"
        urls = []
        for number, (suffix, system) in enumerate([
            ("2.16.840.1.113762.1.4.1", "http://terminology.hl7.org/CodeSystem/v3-AdministrativeGender"),
            ("2.16.840.1.113762.1.4.1021.103", null),
            ("2.16.840.1.113762.1.4.1021.102", null),
            ("2.16.840.1.114222.4.11.836", cdc),
            ("2.16.840.1.114222.4.11.837", cdc),
        ]):
            urls.append(oid + suffix)
            member = {"code": f"synthetic-{number}", "system": system, "display": "Exclude this"}
            self.write(f"ValueSet-{suffix}.json", {"url": urls[-1], "expansion": {"total": 1, "contains": [member]}})
        self.sets = {
            "http://hl7.org/fhir/us/core/ValueSet/" + name:
                {"compose": {"include": [{"valueSet": [urls[i]]} for i in indices]}}
            for name, indices in [("birthsex", (0, 1)), ("omb-race-category", (2, 3)), ("omb-ethnicity-category", (2, 4))]
        }

    def write(self, name, data):
        (self.root / name).write_text(json.dumps(data))

    def test_members_only_from_named_sources(self):
        (self.root / "ValueSet-unrelated.json").write_text("must not be read")
        result = demographics(self.root, self.sets)
        self.assertEqual(result.keys(), self.sets.keys())
        for members in result.values():
            self.assertEqual(len(members), 2)
            self.assertTrue(all(display == "" for _, _, display in members))

    def test_incomplete_or_unreviewed_expansion_is_refused(self):
        source = self.root / "ValueSet-2.16.840.1.114222.4.11.836.json"
        data = json.loads(source.read_text())
        for change in [{"offset": 1}, {"total": 2}, {"contains": [{"system": "urn:other", "code": "x"}]}]:
            self.write(source, {**data, "expansion": {**data["expansion"], **change}})
            with self.assertRaises(ValueError):
                demographics(self.root, self.sets)
