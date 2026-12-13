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
	const passRate = run.total > 0 ? run.passed / run.total : 0;
	const expected = baseline.walk_suite?.expected_pass_rate ?? 1.0;
	if (passRate < expected) {
		failures.push(`walk_suite pass rate ${run.passed}/${run.total} < ${expected}`);
	}
	console.log(
		`Walk suite (${run.browser}): ${run.passed}/${run.total} passed, base=${run.base_s}s, overhead=${run.walk_overhead_s}s`,
	);
} else {
	console.error("Unrecognized benchmark JSON shape");
	process.exit(2);
}

if (failures.length > 0) {
	for (const f of failures) console.error(`REGRESSION: ${f}`);
	process.exit(1);
}
console.log("Benchmark check passed (no regressions).");
