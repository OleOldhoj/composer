#!/usr/bin/env python3
"""Benchmark RustComposer against Composer on a real project.

usage: bench.py <project-dir-with-composer.json-and-lock> [runs] [--copy dir ...]

Scenarios (median of `runs`, default 3):
  cold     empty caches, no vendor/          (first install on a new machine)
  warm     warm caches, no vendor/           (fresh clone, CI with cache)
  nochange warm caches, vendor/ up to date   (re-running install)
Prints a JSON line per scenario; the --copy dirs (e.g. app src tests) are
copied next to composer.json so classmap autoloads resolve.
"""
import json, os, shutil, statistics, subprocess, sys, tempfile, time

RC = os.environ.get("RUSTCOMPOSER", "rustcomposer")
args = sys.argv[1:]
copy = args[args.index("--copy") + 1:] if "--copy" in args else []
args = args[: args.index("--copy")] if "--copy" in args else args
src = os.path.abspath(args[0])
runs = int(args[1]) if len(args) > 1 else 3
work = tempfile.mkdtemp(prefix="rcbench-")


def fresh(name):
    d = os.path.join(work, name)
    shutil.rmtree(d, ignore_errors=True)
    os.makedirs(d)
    for f in ("composer.json", "composer.lock"):
        shutil.copy(os.path.join(src, f), d)
    for c in copy:
        if os.path.isdir(os.path.join(src, c)):
            shutil.copytree(os.path.join(src, c), os.path.join(d, c))
    return d


def timed(cmd, cwd, env):
    t = time.perf_counter()
    subprocess.run(cmd, cwd=cwd, env={**os.environ, **env}, check=True,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return time.perf_counter() - t


tools = {
    "composer": (["composer", "install", "--no-scripts", "--no-interaction", "-q"], "COMPOSER_CACHE_DIR"),
    "rustcomposer": ([RC, "install", "-q"], "RUSTCOMPOSER_HOME"),
}
results = {}
for tool, (cmd, cache_var) in tools.items():
    cache = os.path.join(work, f"cache-{tool}")
    env = {cache_var: cache}
    cold, warm, nochange = [], [], []
    for _ in range(runs):
        shutil.rmtree(cache, ignore_errors=True)
        d = fresh(tool)
        cold.append(timed(cmd, d, env))
        d = fresh(tool)
        warm.append(timed(cmd, d, env))
        nochange.append(timed(cmd, d, env))
    results[tool] = {k: round(statistics.median(v), 3) for k, v in
                     (("cold", cold), ("warm", warm), ("nochange", nochange))}

lock = json.load(open(os.path.join(src, "composer.lock")))
n = len(lock.get("packages", [])) + len(lock.get("packages-dev", []))
for scenario in ("cold", "warm", "nochange"):
    c, r = results["composer"][scenario], results["rustcomposer"][scenario]
    print(json.dumps({"project": os.path.basename(src), "packages": n, "scenario": scenario,
                      "composer_s": c, "rustcomposer_s": r, "speedup": round(c / r, 1)}))
shutil.rmtree(work, ignore_errors=True)
