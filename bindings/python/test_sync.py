import itertools
import json
import os.path
import unittest
import glob
import os
from datetime import datetime, timezone

import zen

os.environ['__ZEN_MOCK_UTC_TIME'] = '2025-08-19T16:55:02.078Z'

def loader(key):
    with open("../../test-data/" + key, "r") as f:
        return f.read()

def graph_loader(key):
    with open("../../test-data/graphs/" + key, "r") as f:
        return f.read()

def custom_handler(request):
    p1 = request.get_field("prop1")
    return {
        "output": {"sum": p1}
    }


# The test based on unittest module
class ZenEngine(unittest.TestCase):
    def test_version_2_options(self):
        engine = zen.ZenEngine({"loader": loader, "version": 2})
        decision = engine.get_decision("clock.json")
        at = datetime(2025, 8, 19, 23, 30, tzinfo=timezone.utc)
        options = {"now": at.isoformat(), "timezone": "Europe/Berlin", "seed": 7}
        result = engine.evaluate("clock.json", {}, options)["result"]

        self.assertEqual(result["at"], "2025-08-20 01:30")
        for now in [at, int(at.timestamp() * 1000)]:
            same = {**options, "now": now}
            self.assertEqual(decision.evaluate({}, same)["result"], result)
            batch = engine.evaluate_batch([{"key": "clock.json", "context": {}}], same)
            self.assertEqual(batch[0]["data"]["result"], result)
        other = engine.evaluate("clock.json", {}, {**options, "seed": 2**64 - 1})["result"]
        self.assertNotEqual(other["draw"], result["draw"])

    def test_refuses_options_it_cannot_read(self):
        engine = zen.ZenEngine({"loader": loader, "version": 2})
        for wrong in [{"now": "today"}, {"now": datetime(2025, 8, 19)}, {"now": 10**15}, {"timezone": "Mars"}]:
            with self.assertRaisesRegex(ValueError, "invalid (now|timezone)"):
                engine.evaluate("clock.json", {}, wrong)
        with self.assertRaisesRegex(ValueError, "unknown engine version 3, expected 1 or 2"):
            zen.ZenEngine({"version": 3})

    def test_version_2_trace(self):
        engine = zen.ZenEngine({"loader": loader, "version": 2})
        trace = engine.evaluate("table.json", {"input": 12}, {"trace": True})["trace"]
        self.assertEqual((trace["version"], trace["kind"]), (2, "graph"))

    def test_decision_using_loader(self):
        engine = zen.ZenEngine({"loader": loader})
        r1 = engine.evaluate("function.json", {"input": 5})
        r2 = engine.evaluate("table.json", {"input": 2})
        r3 = engine.evaluate("table.json", {"input": 12})

        self.assertEqual(r1["result"]["output"], 10)
        self.assertEqual(r2["result"]["output"], 0)
        self.assertEqual(r3["result"]["output"], 10)

    def test_decisions_using_getDecision(self):
        engine = zen.ZenEngine({"loader": loader})

        functionDecision = engine.get_decision("function.json")
        tableDecision = engine.get_decision("table.json")

        r1 = functionDecision.evaluate({"input": 10})
        r2 = tableDecision.evaluate({"input": 5})
        r3 = tableDecision.evaluate({"input": 12})

        self.assertEqual(r1["result"]["output"], 20)
        self.assertEqual(r2["result"]["output"], 0)
        self.assertEqual(r3["result"]["output"], 10)

    def test_create_decisions_from_content(self):
        engine = zen.ZenEngine()
        with open("../../test-data/function.json", "r") as f:
            functionContent = f.read()
        functionDecision = engine.create_decision(functionContent)

        r = functionDecision.evaluate({"input": 15})
        self.assertEqual(r["result"]["output"], 30)

    def test_engine_custom_handler(self):
        engine = zen.ZenEngine({"loader": loader, "customHandler": custom_handler})
        r1 = engine.evaluate("custom.json", {"a": 10})
        r2 = engine.evaluate("custom.json", {"a": 20})
        r3 = engine.evaluate("custom.json", {"a": 30})

        self.assertEqual(r1["result"]["sum"], 20)
        self.assertEqual(r2["result"]["sum"], 30)
        self.assertEqual(r3["result"]["sum"], 40)

    def test_static_loader_config(self):
        with open("../../test-data/table.json", "r") as f:
            table_content = json.loads(f.read())

        engine = zen.ZenEngine({"loader": {"type": "static", "content": {"table.json": table_content}}})
        r1 = engine.evaluate("table.json", {"input": 2})
        r2 = engine.evaluate("table.json", {"input": 12})

        self.assertEqual(r1["result"]["output"], 0)
        self.assertEqual(r2["result"]["output"], 10)
        self.assertRaises(RuntimeError, engine.evaluate, "missing.json", {})

    def test_fs_loader_config(self):
        engine = zen.ZenEngine({"loader": {"type": "fs", "path": "../../test-data"}})
        r1 = engine.evaluate("table.json", {"input": 2})
        r2 = engine.evaluate("table.json", {"input": 12})

        self.assertEqual(r1["result"]["output"], 0)
        self.assertEqual(r2["result"]["output"], 10)

    def test_zip_loader_config(self):
        import io
        import zipfile

        buffer = io.BytesIO()
        with zipfile.ZipFile(buffer, "w", zipfile.ZIP_DEFLATED) as archive:
            with open("../../test-data/table.json", "rb") as f:
                archive.writestr("table.json", f.read())

        engine = zen.ZenEngine({"loader": {"type": "zip", "bytes": buffer.getvalue()}})
        r1 = engine.evaluate("table.json", {"input": 2})
        r2 = engine.evaluate("table.json", {"input": 12})

        self.assertEqual(r1["result"]["output"], 0)
        self.assertEqual(r2["result"]["output"], 10)

    def test_evaluate_batch(self):
        engine = zen.ZenEngine({"loader": {"type": "fs", "path": "../../test-data"}})
        results = engine.evaluate_batch([
            {"key": "table.json", "context": {"input": 12}},
            {"key": "missing.json", "context": {}},
            {"key": "table.json", "context": {"input": 5}},
        ])

        self.assertEqual(len(results), 3)
        self.assertTrue(results[0]["success"])
        self.assertEqual(results[0]["data"]["result"]["output"], 10)
        self.assertFalse(results[1]["success"])
        self.assertIn("error", results[1])
        self.assertTrue(results[2]["success"])
        self.assertEqual(results[2]["data"]["result"]["output"], 0)

    def test_evaluate_batch_empty(self):
        engine = zen.ZenEngine({"loader": loader})
        self.assertEqual(engine.evaluate_batch([]), [])

    def test_evaluate_expression(self):
        result = zen.evaluate_expression("sum(a)", {"a": [1, 2, 3, 4]})
        self.assertEqual(result, 10)

    def test_evaluate_unary_expression(self):
        result = zen.evaluate_unary_expression("'FR', 'ES', 'GB'", {"$": "GB"})
        self.assertEqual(result, True)

    def test_render_template(self):
        result = zen.render_template("{{ a + b }}", {"a": 10, "b": 20})
        self.assertEqual(result, 30)

    def test_sleep_function(self):
        engine = zen.ZenEngine({"loader": loader, "customHandler": custom_handler})

        engine.evaluate("sleep-function.json", {})
        self.assertTrue(True)

    def test_http_function(self):
        engine = zen.ZenEngine({"loader": loader, "customHandler": custom_handler})

        engine.evaluate("http-function.json", {})
        self.assertTrue(True)

    def test_additional_options(self):
        engine = zen.ZenEngine({"loader": loader, "customHandler": custom_handler})

        engine.evaluate("sleep-function.json", {}, {"trace": True})
        self.assertTrue(True)

    def test_evaluate_graphs(self):
        engines = [zen.ZenEngine({"loader": graph_loader, "version": version}) for version in (1, 2)]
        json_files = glob.glob("../../test-data/graphs/*.json")

        for engine, json_file in itertools.product(engines, json_files):
            with open(json_file, "r") as f:
                json_contents = json.loads(f.read())

            for test_case in json_contents["tests"]:
                key = os.path.basename(json_file)

                engine_response = engine.evaluate(key, test_case["input"])
                decision = engine.get_decision(key)
                decision_response = decision.evaluate(test_case["input"])

                self.assertEqual(engine_response["result"], test_case["output"], key)
                self.assertEqual(decision_response["result"], test_case["output"], key)

if __name__ == '__main__':
    unittest.main()
