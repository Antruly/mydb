#!/usr/bin/env python3
"""Evaluate frozen RRF lists with graded relevance judgments, without a server.

Each JSONL record supplies ordered branches and [identity, relevance] labels.
Identities are integers, binary-collated strings or fixed tuples of those types.
Rows retain duplicate positions. The optional exact_branches use the same
eligibility predicates and windows. See docs/hybrid-search.md.
"""
import argparse
import json
import math
from pathlib import Path
from statistics import fmean

from rrf_bench import oracle


def _number(value):
    if type(value) not in (int, float) or value < 0 or not math.isfinite(value):
        raise ValueError("expected a nonnegative finite number")
    return value


def evaluate(record, k):
    if type(k) is not int or k <= 0:
        raise ValueError("k must be a positive integer")
    branches = record["branches"]
    if not isinstance(branches, list) or not 2 <= len(branches) <= 8:
        raise ValueError("expected 2 to 8 ordered branches")
    constant = record.get("rank_constant", 60)
    if type(constant) is not int or not 0 <= constant < 2**32:
        raise ValueError("invalid rank constant")
    weights = [_number(x) for x in record.get("weights", [1] * len(branches))]
    if (len(weights) != len(branches) or not any(weights)
            or not math.isfinite(sum(w / (constant + 1) for w in weights))):
        raise ValueError("invalid weights")

    domain = None

    def key(value):
        nonlocal domain
        fields = tuple(value) if isinstance(value, list) else (value,)
        if not fields or any(type(v) not in (int, str) for v in fields):
            raise ValueError("invalid identity")
        types = tuple(map(type, fields))
        if domain is None:
            domain = types
        if types != domain:
            raise ValueError("inconsistent identity domains")
        return fields

    def lists(raw):
        if (not isinstance(raw, list) or len(raw) != len(weights)
                or any(not isinstance(rows, list) for rows in raw)):
            raise ValueError("expected an ordered list per weight")
        return [[key(item) for item in rows] for rows in raw]

    def fused(rows):
        return [r[:-3] for r in oracle(rows, weights, constant, k)]

    labels = {}
    for identity, grade in record["labels"]:
        identity = key(identity)
        if identity in labels:
            raise ValueError("repeated judgment for the same identity")
        labels[identity] = _number(grade)
    relevant = {identity for identity, grade in labels.items() if grade}
    ranked = lists(branches)
    top = fused(ranked)

    def recall(rows):
        return len(relevant.intersection(rows)) / len(relevant) if relevant else None

    # Linear gains, normalized before summation to avoid overflow for large grades.
    def dcg(grades):
        return sum((grade / peak) / math.log2(rank + 1) for rank, grade in enumerate(grades, 1))

    peak = max(labels.values(), default=0)
    ideal = dcg(sorted(labels.values(), reverse=True)[:k]) if peak else 0
    result = dict(query=record.get("query"), group=record.get("group", "all"),
                  branch_recall=[recall(rows) if w else None for rows, w in zip(ranked, weights)],
                  recall=recall(top), insufficient=len(top) < k,
                  reciprocal_rank=next((1 / i for i, item in enumerate(top, 1) if item in relevant),
                                       0.0) if relevant else None,
                  ndcg=dcg(labels.get(item, 0) for item in top) / ideal if ideal else None,
                  exact_overlap=None)
    if "exact_branches" in record:
        reference = fused(lists(record["exact_branches"]))
        if reference:
            result["exact_overlap"] = len(set(top).intersection(reference)) / len(reference)
    return result


def summarize(records, k):
    results = [evaluate(record, k) for record in records]
    if not results:
        raise ValueError("no queries to score")
    groups = {}
    for r in results:
        groups.setdefault(r["group"], []).append(r)

    def mean(values):
        defined = [v for v in values if v is not None]
        return fmean(defined) if defined else None

    summary = {}
    for label, rows in groups.items():
        widths = {len(r["branch_recall"]) for r in rows}
        if len(widths) != 1:
            raise ValueError("keep branch counts and meanings fixed within a group")
        summary[label] = dict(
            queries=len(rows), judged=sum(r["recall"] is not None for r in rows),
            branch_recall=[mean(values) for values in zip(*(r["branch_recall"] for r in rows))],
            recall=mean(r["recall"] for r in rows), mrr=mean(r["reciprocal_rank"] for r in rows),
            ndcg=mean(r["ndcg"] for r in rows), exact_overlap=mean(r["exact_overlap"] for r in rows),
            insufficient_rate=mean(r["insufficient"] for r in rows))
    return dict(k=k, groups=summary, queries=results)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("input", type=Path)
    parser.add_argument("--k", type=int, default=20)
    args = parser.parse_args()
    with args.input.open(encoding="utf-8") as stream:
        report = summarize((json.loads(line) for line in stream if line.strip()), args.k)
    print(json.dumps(report, ensure_ascii=False, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
