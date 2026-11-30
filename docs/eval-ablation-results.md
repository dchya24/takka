# Loop-behaviour ablation: first results

Status: **preliminary**. One live task per feature, one model, small samples.
Treat the direction of each effect as a lead to confirm, not as a verdict.

Setup: live lane, model `glm-5.3-flash` (priced at $0.15 in / $0.50 out / $0.03
cache-read per 1M tokens; the provider reports no cache hits), hermetic
agent prompt, `PermissionMode::Yolo`. Each feature is switched off with
`takka-eval run --disable <loop-nudge|auto-retry|budget-shaping>`; the
defaults (all on) are what ships. Per-run records come from `run_details` in
the result files.

## Results

| Feature | Task | ON | OFF |
|---|---|---|---|
| P-02 transient auto-retry | `flaky-api-token` (n=5 each) | 5/5 pass, 3 iterations, retry fired 5/5 | 4/5 pass; the failing run stopped at iteration 2 |
| P-06 tool-budget shaping | `tight-three-modules`, cap 7 (n=5 each) | 5/5 pass, mean 5.8 iterations, shaping fired 3/5, forced finalization 1/5 | 5/5 pass, mean 6.0 iterations, forced finalization 2/5 |
| P-01 semantic loop nudge | `chain-hop` (n=10 each, interleaved ON/OFF) | 10/10 pass, median 14 iterations, nudge fired 9/10 | 10/10 pass, median 17 iterations |

`chain-hop` cost and speed (interleaved, so provider latency drift hits both
sides equally):

| | Nudge ON | Nudge OFF |
|---|---|---|
| Total cost | $0.36 | $0.22 (one $0.12 outlier) |
| Typical run | $0.03 - 0.04 | about $0.009 |
| Mean wall time per run | 84 s | 47 s |
| Prompt tokens per iteration | about 14,400 | about 7,000 |
| Completion tokens per iteration | about 380 | about 150 |

An earlier non-interleaved batch of `chain-hop` had 3 of 5 ON runs hit the
300 s task timeout (OFF: 0 of 5). The interleaved rerun saw no timeouts, but
ON runs were again the slow ones (longest 212 s).

## Reading

- **P-02 retry: keep.** It fires every time the scripted 503 appears and the
  OFF run that gave up is what the feature exists to prevent. n=5 is too small
  to claim the pass-rate difference on its own.
- **P-06 shaping: keep, low confidence.** The effect is within noise on this
  task; the only visible difference is fewer forced finalizations (1/5 vs
  2/5). Needs tasks where the cap actually binds to say more.
- **P-01 nudge: tune.** On `chain-hop` it did not improve pass rate and made
  runs about 4x more expensive and 1.8x slower per run. That task legitimately
  reads the same file many times at different offsets, so it is closer to a
  false-positive case than to a real loop. The detector ignores
  `offset`/`line`/`limit`-style arguments, so legitimate paging looks like
  re-reading. Why the nudge makes the model use more tokens per step is not
  established (no transcript was inspected).

## Caveats

- One model, one task per feature, small n; no significance testing.
- `log-first-error` never fires the nudge (the model greps instead of paging)
  and carries no information about P-01. It is a candidate to drop.
- Runs killed by the timeout used to report zero metrics; that is fixed (the
  child streams its events to a log), but no live run has exercised it yet.
- Cache read is 0% for this provider, so cost comparisons here ignore caching.

## Follow-up: tuned P-01 detector

A traced `chain-hop` run showed the model making efficient single-line reads
(`limit: 1`) at distinct offsets. The nudge fired anyway; the next steps were
two 1000-line reads of the whole file, which explains the roughly 2x prompt
tokens per iteration. The semantic detector now counts a call only if it
re-visits lines already seen in the window (overlapping range), has no range,
or is the first visit to the target. After the change `chain-hop` ran 10/10
with the nudge firing in 0/10 runs (median 18 iterations). Cost and wall time
for that batch were not recorded per run, so the saving versus the OFF numbers
above is not measured; the unit tests cover both the distinct-range (quiet) and
overlapping-range (nudge) cases. Still unverified: that the nudge helps on a
genuine thrash, for which there is no live task yet.

## Second round: more P-02 and P-06 tasks

Six more live-only tasks (all Python, local fixtures), each first checked with
the feature on to confirm it actually fires, then run ON/OFF interleaved, 5
runs per side, same model. Iteration caps of the three P-06 tasks were lowered
after a first trigger check (cap 8 never made shaping fire on
`tight-rename-across`; it now uses 6, the other two use 7).

| Task | Feature | ON | OFF |
|---|---|---|---|
| `flaky-two-endpoints` | P-02 | 5/5 pass, 3 iterations in every run, retry fired 5/5 | 5/5 pass, 4-5 iterations |
| `flaky-paginated` | P-02 | 5/5 pass, mean 5.2 iterations, retry fired 2/5 | 5/5 pass, mean 6.6 iterations |
| `persistent-404-control` | P-02 (control) | 3/3 pass, retry fired 0/3 (n=3, ON only) | not run: nothing to switch off |
| `tight-rename-across` (cap 6) | P-06 | 5/5 pass, shaping 5/5, forced finalization 1/5 | 5/5 pass, forced finalization 1/5 |
| `tight-chained-configs` (cap 7) | P-06 | 5/5 pass, shaping 2/5, forced finalization 1/5 | 5/5 pass, forced finalization 2/5 |
| `tight-four-functions` (cap 7) | P-06 | 5/5 pass, shaping 4/5, forced finalization 0/5 | 5/5 pass, forced finalization 1/5 |

Reading, together with the first round:

- **P-02 retry: keep.** Across both new tasks it saves iterations (roughly 1 to
  1.5 per run) and about 30% of the cost, and the control task shows it does not
  retry a persistent 404. It did not change pass rate: without it the model
  retries the failed call itself one turn later. The benefit is efficiency, not
  correctness, on this model and these tasks.
- **P-06 shaping: no measurable benefit, no measured harm.** Over the four
  P-06 tasks (20 runs per side) forced finalization happened in 3 ON runs and 6
  OFF runs, but every one of those runs still passed, so cutting the number of
  cap hits did not turn into a pass-rate difference. Iterations and cost were
  the same. The value shaping is meant to deliver (finishing before the cap
  instead of failing at it) was never tested, because none of these runs failed
  at the cap. Keep it as low-risk, but do not claim it helps yet.
- **Still open for P-01:** no task where the nudge helps on a genuine thrash.

## Third round: tighter caps for P-06

Goal: find a cap where runs fail at the cap without shaping, so that shaping
has something to rescue. The caps of three P-06 tasks were lowered
temporarily (not committed): `tight-four-functions` and `tight-chained-configs`
to 5, `tight-rename-across` to 4. 3 runs per side, interleaved, same model.

| Task (cap) | ON | OFF |
|---|---|---|
| `tight-four-functions` (5) | 3/3 pass, shaping 3/3, all finalized | 3/3 pass, all finalized |
| `tight-chained-configs` (5) | 2/3 pass, shaping 3/3, all finalized | 2/3 pass, all finalized |
| `tight-rename-across` (4) | 1/3 pass, shaping 0/3, all finalized | 2/3 pass, all finalized |

Reading: failures at the cap do appear now (chained-configs and
rename-across), but shaping did not turn any of them into a pass. ON passed
6/9 and OFF 7/9, which is noise at n=3. At a cap of 4 or 5 the 80% and 90%
thresholds fall on the last one or two iterations (shaping did not fire at all
on `tight-rename-across`), so there is little room for shaping to change the
run. Every run, ON or OFF, ended in forced finalization, so these caps are
too tight to say anything about shaping beyond "it does not rescue a run that
needs more iterations than the cap allows". The P-06 verdict stays: no
measured benefit, no measured harm.

## Fourth round: clearing of old tool results

Prompted by a real Zed ACP session ("analisa project ini", 57 tool calls in two
minutes) that re-globbed and re-read the same files, and said itself that
earlier results had been cleared from context. Only the newest 6 tool results (the default at the time; now 20)
(`DEFAULT_KEEP_RECENT_TOOL_RESULTS`) are sent verbatim; older ones become
"[Cleared: ... Re-run the tool if you need this output.]" on every request,
whatever the context size. New switch: `--disable result-clearing` keeps every
result verbatim. New live task `survey-modules` (12 small modules, write a
report from their headers and constants; a grep or a few reads is enough).

Interleaved, 5 runs per side, same model; all runs passed.

| | Clearing ON (shipped) | Clearing OFF |
|---|---|---|
| Iterations per run | 6, 10, 6, 21, 21 (median 10) | 8, 8, 7, 8, 12 (median 8) |
| Tool calls per run | 7, 21, 9, 59, 54 (mean 30) | 18, 18, 19, 19, 23 (mean 19) |
| Mean cost | $0.0092 | $0.0070 |
| Mean wall time | 32 s | 21 s |

A separate trigger run with clearing ON took 22 iterations and 56 tool calls,
so 3 of 6 ON runs spiralled to 21+ iterations versus 0 of 5 OFF runs. The two
long ON runs were the ones where budget shaping also fired. ON also had the
cheapest runs (6 iterations), so the cost is in the tail, not the typical case.

Window of 20 (8 runs, run separately from the table above through a temporary
override that is not in the repo, so provider drift is not controlled): all 8
passed, 7 to 10 iterations (median 7), 11 to 20 tool calls (mean 17.9), mean
cost $0.0061, mean 20 s. No run spiralled. These numbers match the OFF column,
but this task needs about 19 tool results in total, so a window of 20 keeps
nearly everything and the task cannot tell 20 from unlimited. It shows that a
larger window removes the spiral here; it does not say how large is enough on
longer explorations.

Reading: with a small window the model sometimes loses what it read and
re-reads it, which is the pattern seen in the real session. Not established:
that the same happens on other models or tasks, or what a larger window (or
clearing only under context pressure) would do; n is small and one task.

## Next

1. Inspect a `chain-hop` ON transcript after the first nudge to see what
   changes in the model's behaviour.
2. Add P-01 tasks with a genuine thrash (nudge should help) next to
   legitimate-paging cases (nudge should stay quiet), then re-run interleaved.
3. P-06: tighter caps (third round) did not show a rescue effect. A better
   test needs a larger cap (10+) with a task where the model dithers over
   read-only calls; until then the feature has no demonstrated effect.
   (P-02 now has three tasks; see the second round.)

Raw result files are not committed; regenerate with `takka-eval run --lane
live --config <config> --model glm-5.3-flash --n 5 [--disable <feature>]`.
