#!/usr/bin/env python3
"""Recall@5 and MRR of `dx search` over a question set.

    python3 scripts/search-eval.py QUESTIONS.tsv [DX_BINARY] [--k 5] [--misses]

QUESTIONS.tsv: one question a line, tab-separated: workspace, question, gold, kind.
gold is `path` (a hit on that file), `path#block` (that block of a document), or
`quote:<text>` (a hit whose answering block contains the text; chat turns and notes).
A path matches when the hit's path ends with it, so absolute and relative both work.
Prints recall@k and MRR (over the top 20) per kind and overall; --misses lists the misses.
"""
import json
import subprocess
import sys
from collections import defaultdict


def norm(text):
    return ' '.join(text.split()).lower()


def hit_matches(hit, gold):
    if gold.startswith('quote:'):
        return norm(gold[6:]) in norm(hit.get('text') or '')
    path, _, block = gold.partition('#')
    if not hit['path'].endswith(path):
        return False
    return not block or hit.get('block') == block


def main():
    args = [a for a in sys.argv[1:] if not a.startswith('--')]
    k = int(sys.argv[sys.argv.index('--k') + 1]) if '--k' in sys.argv else 5
    if '--k' in sys.argv:
        args.remove(str(k))
    questions, dx = args[0], (args[1] if len(args) > 1 else 'dx')
    by_kind = defaultdict(lambda: [0, 0, 0.0])
    misses = []
    for line in open(questions, encoding='utf-8'):
        parts = line.rstrip('\n').split('\t')
        if len(parts) < 4 or line.startswith('#'):
            continue
        workspace, question, gold, kind = parts[:4]
        out = subprocess.run([dx, 'search', question, workspace, '--limit', '20', '--json'],
                             capture_output=True, text=True, stdin=subprocess.DEVNULL).stdout
        hits = [json.loads(h) for h in out.splitlines() if h.startswith('{')]
        rank = next((i + 1 for i, h in enumerate(hits) if hit_matches(h, gold)), None)
        for key in (kind, 'all'):
            row = by_kind[key]
            row[0] += 1
            row[1] += 1 if rank and rank <= k else 0
            row[2] += 1.0 / rank if rank else 0.0
        if not rank or rank > k:
            misses.append((kind, rank, question, gold, hits[0]['path'] + '#' + str(hits[0].get('block')) if hits else '-'))
    print(f"{'kind':10} {'n':>4} {'recall@' + str(k):>9} {'MRR':>6}")
    for key in sorted(by_kind, key=lambda key: (key == 'all', key)):
        n, found, rr = by_kind[key]
        print(f'{key:10} {n:4} {found / n:9.3f} {rr / n:6.3f}')
    if '--misses' in sys.argv:
        for miss in misses:
            print('MISS', *miss, sep='\t')


if __name__ == '__main__':
    main()
