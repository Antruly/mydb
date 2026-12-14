"""Independent expectations for the offline RRF evaluation."""
import math
import unittest

from rrf_quality import evaluate, summarize


class QualityTests(unittest.TestCase):
    def test_graded_relevance_duplicates_and_exact_reference(self):
        row = evaluate(dict(branches=[[1, 1, 2], [2, 3]], rank_constant=0,
                            weights=[1, 2], labels=[[1, 3], [2, 1], [8, 2]],
                            exact_branches=[[8, 1, 2], [2, 3]]), 2)
        self.assertEqual(row["branch_recall"], [2/3, 1/3])
        self.assertEqual(row["recall"], 2/3)
        self.assertEqual(row["reciprocal_rank"], 1)
        self.assertEqual(row["exact_overlap"], 0.5)
        self.assertAlmostEqual(row["ndcg"], (1 + 3/math.log2(3)) / (3 + 2/math.log2(3)))

    def test_composite_keys_disabled_inputs_and_unjudged_queries(self):
        fixture = dict(group="text", branches=[[[1, "x"], [2, "x"]], [[3, "x"]]],
                       weights=[1, 0], labels=[[[2, "x"], 1]])
        report = summarize([fixture, {**fixture, "labels": []}], 3)["groups"]["text"]
        self.assertEqual(report["branch_recall"], [1, None])
        self.assertEqual(report["mrr"], 0.5)
        self.assertEqual(report["judged"], 1)
        self.assertEqual(report["insufficient_rate"], 1)
        self.assertIsNone(report["exact_overlap"])

    def test_contract_errors(self):
        base = dict(branches=[[1], [2]], labels=[[2, 1]])
        for patch in [dict(branches=[[1]]), dict(weights=[0, 0]), dict(weights=[1, math.inf]),
                      dict(rank_constant=-1), dict(branches=[[1], ["2"]]), dict(labels=[[None, 1]]),
                      dict(labels=[[1, 1], [1, 2]]), dict(exact_branches=[[1]])]:
            with self.assertRaises(ValueError):
                evaluate({**base, **patch}, 1)


if __name__ == "__main__":
    unittest.main()
