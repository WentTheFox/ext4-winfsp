#!/usr/bin/env python3
"""Compare and record ext4bench results.

    bench-compare.py compare OLD.json NEW.json [--fail-over PCT] [--markdown]
    bench-compare.py record HISTORY.jsonl RESULT.json --commit SHA
    bench-compare.py last HISTORY.jsonl            # newest entry, as a result file

Results are only comparable when taken on the same machine (or the same kind
of CI runner).  Times are microseconds per unit of work, lower is better.
`compare` exits 1 if any workload got more than --fail-over percent slower
and at least --min-abs-us microseconds per unit slower.
"""
import argparse, datetime, json, sys


def load(path):
    with open(path, encoding="utf-8") as f:
        return json.load(f)


def us(metric):
    return metric["us_per_unit"] if isinstance(metric, dict) else metric


def compare(args):
    old, new = load(args.old)["metrics"], load(args.new)["metrics"]
    rows, worst = [], 0.0
    for name in new:
        n = us(new[name])
        if name not in old:
            rows.append((name, None, n, None))
            continue
        o = us(old[name])
        change = (n / o - 1) * 100 if o else 0.0  # + is slower
        # A shared CI runner cannot resolve a fraction of a microsecond, so a
        # big percentage on a tiny absolute change is not a regression.
        if n - o >= args.min_abs_us:
            worst = max(worst, change)
        rows.append((name, o, n, change))

    def verdict(c):
        if c is None:
            return "new"
        if c > 25:
            return "SLOWER"
        if c < -25:
            return "faster"
        return "same"

    if args.markdown:
        print("| workload | before (us) | after (us) | change | |")
        print("|---|---:|---:|---:|---|")
        for name, o, n, c in rows:
            print(f"| {name} | {'' if o is None else f'{o:.2f}'} | {n:.2f} | "
                  f"{'' if c is None else f'{c:+.0f}%'} | {verdict(c)} |")
    else:
        print(f"{'workload':<22} {'before us':>11} {'after us':>11} {'change':>8}")
        for name, o, n, c in rows:
            print(f"{name:<22} {'-' if o is None else f'{o:11.2f}':>11} {n:11.2f} "
                  f"{'-' if c is None else f'{c:+7.0f}%':>8}  {verdict(c)}")
    if args.fail_over is not None and worst > args.fail_over:
        print(f"\nFAIL: a workload is {worst:.0f}% slower (limit {args.fail_over:.0f}%)",
              file=sys.stderr)
        return 1
    return 0


def record(args):
    res = load(args.result)
    entry = {
        "commit": args.commit,
        "date": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "label": res.get("label", ""),
        "metrics": {k: us(v) for k, v in res["metrics"].items()},
    }
    with open(args.history, "a", encoding="utf-8") as f:
        f.write(json.dumps(entry, sort_keys=True) + "\n")
    return 0


def last(args):
    try:
        with open(args.history, encoding="utf-8") as f:
            lines = [l for l in f if l.strip()]
    except FileNotFoundError:
        lines = []
    if not lines:
        print("no history yet", file=sys.stderr)
        return 2
    print(json.dumps(json.loads(lines[-1])))
    return 0


def main():
    p = argparse.ArgumentParser()
    sub = p.add_subparsers(dest="cmd", required=True)
    c = sub.add_parser("compare")
    c.add_argument("old"); c.add_argument("new")
    c.add_argument("--fail-over", type=float)
    c.add_argument("--min-abs-us", type=float, default=5.0,
                   help="ignore slowdowns smaller than this many us per unit (default 5)")
    c.add_argument("--markdown", action="store_true")
    c.set_defaults(fn=compare)
    r = sub.add_parser("record")
    r.add_argument("history"); r.add_argument("result"); r.add_argument("--commit", required=True)
    r.set_defaults(fn=record)
    l = sub.add_parser("last")
    l.add_argument("history")
    l.set_defaults(fn=last)
    args = p.parse_args()
    sys.exit(args.fn(args))


if __name__ == "__main__":
    main()
