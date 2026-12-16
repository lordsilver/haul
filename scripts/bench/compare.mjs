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
const duration = (n) => Number.isFinite(n) && n >= 0;
const label = (s) => typeof s === "string" && s.trim().length > 0;
function requireReport(ok, reason) {
	if (!ok) {
		console.error("Invalid benchmark report: " + reason);
		process.exit(2);
	}
}
requireReport(run && typeof run === "object" && !run.partial, "missing or partial run");

if ("isolated_ok" in run) {
	requireReport(
		label(run.version) &&
			duration(run.launch_ms) &&
			duration(run.warm_median_ms) &&
			duration(run.cold_total_ms),
		"browser version and timings required",
	);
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
	const manifest = readJson(new URL("./walk-manifest.json", import.meta.url));
	const ids = new Map(manifest.map((s) => [s.id, s.name]));
	requireReport(
		label(run.browser) && [run.base_s, run.walk_overhead_s, run.elapsed_s].every(duration),
		"walk browser and timings required",
	);
	requireReport(
		Array.isArray(run.scenarios) && run.total === run.scenarios.length && run.total === ids.size,
		"scenario count",
	);
	let passed = 0;
	for (const s of run.scenarios) {
		requireReport(
			s && ids.has(s.id) && label(s.name) && duration(s.took_s) && duration(s.over_s),
			"missing, duplicate or invalid scenario",
		);
		requireReport(["ok", "gap", "FAILED", "SLOW", "GAP CLOSED"].includes(s.verdict), "unknown verdict");
		if (["ok", "gap"].includes(s.verdict)) passed++;
		else if (s.verdict === "GAP CLOSED") console.warn(s.name + ": gap closed, update fixture");
		else failures.push(s.name + ": " + s.verdict);
		ids.delete(s.id);
	}
	requireReport(passed === run.passed, "passed count");
	const ref = baseline.walk_suite ?? {};
	const passRate =
		run.total > 0 ? (passed + run.scenarios.filter((s) => s.verdict === "GAP CLOSED").length) / run.total : 0;
	const expected = ref.expected_pass_rate ?? 1.0;
	if (passRate < expected) {
		failures.push(`walk_suite pass rate ${run.passed}/${run.total} < ${expected}`);
	}
	if (ref.scenarios_total && run.total < ref.scenarios_total) {
		failures.push(`walk_suite ran ${run.total} scenarios, baseline has ${ref.scenarios_total}`);
	}
	// A walk's own time (beyond its pages' and the browser's) may grow by
	// half, plus three seconds for a machine's noise, before it counts.
	const known = new Map((ref.scenarios ?? []).map((s) => [s.id ?? s.name, s]));
	const lines = [];
	for (const s of run.scenarios ?? []) {
		const original = known.has(s.id) ? s.id : manifest.find((entry) => entry.id === s.id).name;
		const was = known.get(original);
		if (!was) {
			lines.push(`  new       ${s.verdict.padEnd(6)} ${s.over_s.toFixed(1).padStart(5)} s  ${s.name}`);
			continue;
		}
		const fine = (v) => v === "ok" || v === "gap";
		const limit = was.over_s * 1.5 + 3;
		let mark = "same";
		if (was.verdict === "gap" && s.verdict === "GAP CLOSED") {
			mark = "better";
		} else if (fine(was.verdict) && !fine(s.verdict)) {
			mark = "WORSE";
			failures.push(`${s.name}: ${was.verdict} -> ${s.verdict}`);
		}
		if (s.over_s > limit) {
			mark = "SLOWER";
			failures.push(`${s.name}: walk ${s.over_s}s > ${limit.toFixed(1)}s (baseline ${was.over_s}s)`);
		} else if (mark === "same" && s.over_s + 1 < was.over_s * 0.67) {
			mark = "faster";
		}
		lines.push(
			`  ${mark.padEnd(9)} ${s.verdict.padEnd(6)} ${s.over_s.toFixed(1).padStart(5)} s (was ${was.over_s.toFixed(1)})  ${s.name}`,
		);
		known.delete(original);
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
