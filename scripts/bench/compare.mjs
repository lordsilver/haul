#!/usr/bin/env node
// Compares a browser-cdp.ps1 or walk-suite JSON run against docs/benchmarks/baseline.json
// and exits non-zero on pass-rate drops, broken invariants, or >35% latency regressions.

import { readFileSync } from "node:fs";

const [baselinePath, runPath, slot = "bundled_ungoogled_chromium"] = process.argv.slice(2);
if (!baselinePath || !runPath) {
	console.error("Usage: node scripts/bench/compare.mjs <baseline.json> <run.json> [browser-slot]");
	process.exit(2);
}

const readJson = (p) => JSON.parse(readFileSync(p, "utf8").replace(/^\uFEFF/, ""));
const baseline = readJson(baselinePath);
const run = readJson(runPath);
const failures = [];

if ("isolated_ok" in run) {
	const ref = baseline.browser_cdp?.[slot];
	if (!ref) {
		console.error(`Unknown baseline slot: ${slot}`);
		process.exit(2);
	}
	for (const key of ["isolated_ok", "download_ok", "canvas_det", "outer_ge_inner"]) {
		if (run[key] !== true) failures.push(`${key}: expected true, got ${run[key]}`);
	}
	if (run.webdriver !== false) {
		failures.push(`webdriver: expected false, got ${run.webdriver}`);
	}
	const maxWarm = Math.round(ref.warm_median_ms * 1.35 + 25);
	if (run.warm_median_ms > maxWarm) {
		failures.push(
			`warm_median_ms regressed: ${run.warm_median_ms}ms > ${maxWarm}ms (baseline ${ref.warm_median_ms}ms)`,
		);
	}
	const maxCold = Math.round(ref.cold_total_ms * 1.5 + 150);
	if (run.cold_total_ms > maxCold) {
		failures.push(
			`cold_total_ms regressed: ${run.cold_total_ms}ms > ${maxCold}ms (baseline ${ref.cold_total_ms}ms)`,
		);
	}
	console.log(
		`Browser CDP (${run.version}): cold=${run.cold_total_ms}ms (base ${ref.cold_total_ms}ms), warm=${run.warm_median_ms}ms (base ${ref.warm_median_ms}ms), isolated=${run.isolated_ok}, download=${run.download_ok}`,
	);
} else if ("passed" in run && "total" in run) {
	const ref = baseline.walk_suite ?? {};
	const passRate = run.total > 0 ? run.passed / run.total : 0;
	const expected = ref.expected_pass_rate ?? 1.0;
	if (passRate < expected) {
		failures.push(`walk_suite pass rate ${run.passed}/${run.total} < ${expected}`);
	}
	if (ref.scenarios_total && run.total < ref.scenarios_total) {
		failures.push(`walk_suite ran ${run.total} scenarios, baseline has ${ref.scenarios_total}`);
	}
	// A walk's own time (beyond its pages' and the browser's) may grow by
	// half, plus three seconds for a machine's noise, before it counts.
	const known = new Map((ref.scenarios ?? []).map((s) => [s.name, s]));
	const lines = [];
	for (const s of run.scenarios ?? []) {
		const was = known.get(s.name);
		if (!was) {
			lines.push(`  new       ${s.verdict.padEnd(6)} ${s.over_s.toFixed(1).padStart(5)} s  ${s.name}`);
			continue;
		}
		const fine = (v) => v === "ok" || v === "gap";
		const limit = was.over_s * 1.5 + 3;
		let mark = "same";
		if (fine(was.verdict) && !fine(s.verdict)) {
			mark = "WORSE";
			failures.push(`${s.name}: ${was.verdict} -> ${s.verdict}`);
		} else if (s.over_s > limit) {
			mark = "SLOWER";
			failures.push(`${s.name}: walk ${s.over_s}s > ${limit.toFixed(1)}s (baseline ${was.over_s}s)`);
		} else if (was.verdict === "gap" && s.verdict === "GAP CLOSED") {
			mark = "better";
		} else if (s.over_s + 1 < was.over_s * 0.67) {
			mark = "faster";
		}
		lines.push(
			`  ${mark.padEnd(9)} ${s.verdict.padEnd(6)} ${s.over_s.toFixed(1).padStart(5)} s (was ${was.over_s.toFixed(1)})  ${s.name}`,
		);
		known.delete(s.name);
	}
	for (const name of known.keys()) {
		if (run.scenarios) failures.push(`${name}: in the baseline, not in this run`);
	}
	console.log(
		`Walk suite (${run.browser}): ${run.passed}/${run.total} passed, base=${run.base_s}s, overhead=${run.walk_overhead_s}s (baseline ${ref.walk_overhead_s ?? "?"}s)`,
	);
	if (lines.length) console.log(lines.join("\n"));
} else {
	console.error("Unrecognized benchmark JSON shape");
	process.exit(2);
}

if (failures.length > 0) {
	for (const f of failures) console.error(`REGRESSION: ${f}`);
	process.exit(1);
}
console.log("Benchmark check passed (no regressions).");
