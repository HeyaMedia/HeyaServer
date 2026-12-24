"""The comparison finds what would break a client."""

import copy
import unittest

from compare import differences

ITEM = {"Id": "a" * 32, "Name": "Card", "UserData": {"Played": False}, "Tags": [],
        "MediaSources": [{"Id": "b" * 32, "Size": 5}], "DateCreated": "2026-01-02T03:04:05.0Z"}
REAL = {"films": {"status": 200, "kind": "application/json", "length": False, "ranges": None,
                  "etag": False, "json": {"Items": [ITEM], "TotalRecordCount": 1}}}


class Differences(unittest.TestCase):
    def found(self, change):
        here = copy.deepcopy(REAL)
        change(here["films"], here["films"]["json"]["Items"][0])
        return " | ".join(text for _, text in differences(REAL, here))

    def test_equal_answers_have_none(self):
        self.assertEqual(self.found(lambda a, i: i.update(Id="c" * 32)), "")
        self.assertEqual(self.found(lambda a, i: a.update(length=True)), "")

    def test_each_kind_of_difference_is_found(self):
        for change, text in (
            (lambda a, i: i.pop("UserData"), "missing .Items[].UserData (object)"),
            (lambda a, i: i["MediaSources"][0].pop("Size"), "missing .Items[].MediaSources[].Size"),
            (lambda a, i: i.update(Tags=None), ".Items[].Tags: list, here null"),
            (lambda a, i: i.update(Id="a-b"), ".Items[].Id: id, here text"),
            (lambda a, i: i.update(DateCreated="2026"), ".DateCreated: time, here text"),
            (lambda a, i: i.update(Extra=1), "unknown .Items[].Extra"),
            (lambda a, i: i.update(Name="Other"), "is 'Card', here 'Other'"),
            (lambda a, i: a["json"].update(TotalRecordCount=9), "is 1, here 9"),
            (lambda a, i: a.update(status=404), "status: 200, here 404"),
            (lambda a, i: a.update(etag=True), "an ETag"),
        ):
            with self.subTest(text):
                self.assertIn(text, self.found(change))
        self.assertEqual(differences(REAL, {}), [("films", "not asked")])


if __name__ == "__main__":
    unittest.main()
