import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync, mkdtempSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawnSync } from "node:child_process";
import vm from "node:vm";
import { setImmediate } from "node:timers/promises";

const recipe = readFileSync(new URL("../../crates/haul-desktop/src/handoff.js", import.meta.url), "utf8");
const api = "https://api.gofile.io/contents/abc123";
function page(fetch) {
	const window = { fetch, __haulDevTools: true };
	window.top = window;
	vm.runInNewContext(recipe, {
		window,
		URL,
		URLSearchParams,
		location: { href: "https://gofile.io/d/abc123" },
		navigator: { userAgent: "test" },
		document: { addEventListener() {} },
		setInterval() {},
	});
	return window;
}
const response = (children, status = 200) => ({
	status,
	clone: () => ({ json: async () => ({ status: "ok", data: { children } }) }),
});
const file = { type: "file", link: "https://files.example/archive.rar" };
test("silence and pending fetch stay distinct until a late file arrives", async () => {
	const pending = Promise.withResolvers();
	const w = page(() => pending.promise);
	assert.equal(w.__haulFolderStage, "waiting");
	const call = w.fetch(api);
	assert.equal(w.__haulFolderStage, "requested");
	pending.resolve(response([file]));
	await call;
	await setImmediate();
	assert.equal(w.__haulHandoff.files[0].url, file.link);
});
for (const [stage, fetch] of Object.entries({
	rejected: async () => {
		throw Error("offline");
	},
	malformed: async () => response(null),
	empty: async () => response({}),
	nested: async () => response([{ type: "folder" }]),
}))
	test(stage, async () => {
		const w = page(fetch);
		await w.fetch(api).catch(() => {});
		await setImmediate();
		assert.equal(w.__haulFolderStage, stage);
		assert.equal(w.__haulHandoff, undefined);
	});
test("foreign and superseded responses cannot override a current limit", async () => {
	const pending = Promise.withResolvers();
	let count = 0;
	const w = page(() => (++count === 2 ? pending.promise : response([], 429)));
	await w.fetch(api + "other");
	assert.equal(w.__haulHandoff, undefined);
	const stale = w.fetch(api);
	await w.fetch(api);
	pending.resolve(response([file]));
	await stale;
	await setImmediate();
	assert.equal(w.__haulHandoff.answered.http, 429);
});
const scenarios = JSON.parse(readFileSync(new URL("./walk-manifest.json", import.meta.url))).map((s) => ({
	...s,
	verdict: "ok",
	over_s: 1,
	took_s: 2,
}));
const full = {
	browser: "example",
	base_s: 1,
	elapsed_s: 30,
	walk_overhead_s: scenarios.length,
	total: scenarios.length,
	passed: scenarios.length,
	scenarios,
};
function compare(t, run, baseline) {
	const dir = mkdtempSync(join(tmpdir(), "haul-bench-"));
	t.after(() => rmSync(dir, { recursive: true, force: true }));
	const path = join(dir, "run.json");
	writeFileSync(path, JSON.stringify(run));
	const base = join(dir, "base.json");
	writeFileSync(base, JSON.stringify(baseline ?? JSON.parse(readFileSync("docs/benchmarks/baseline.json"))));
	return spawnSync(process.execPath, ["scripts/bench/compare.mjs", base, path], { encoding: "utf8" });
}
test("reject incomplete, duplicated, miscounted and partial reports", (t) => {
	for (const run of [
		{ passed: 27, total: 27 },
		{ isolated_ok: true, download_ok: true, canvas_det: true, outer_ge_inner: true, webdriver: false },
		{ ...full, partial: true },
		{ ...full, passed: scenarios.length - 1 },
		{ ...full, scenarios: scenarios.slice(1) },
		{ ...full, scenarios: scenarios.with(1, scenarios[0]) },
		{ ...full, elapsed_s: -1 },
	])
		assert.equal(compare(t, run).status, 2);
});
test("complete report and recovered gap", (t) => {
	const result = compare(t, full);
	assert.equal(result.status, 0, result.stderr);
	const first = scenarios[0];
	const recovered = compare(
		t,
		{ ...full, passed: scenarios.length - 1, scenarios: scenarios.with(0, { ...first, verdict: "GAP CLOSED" }) },
		{ walk_suite: { scenarios: [{ ...first, verdict: "gap" }] } },
	);
	assert.equal(recovered.status, 0, recovered.stderr);
	assert.match(recovered.stdout, /better/);
});
test("an explicit limit keeps Retry-After even when the response has no JSON", async () => {
	const w = page(async () => ({ status: 429, headers: { get: () => "180" } }));
	await w.fetch(api);
	assert.equal(w.__haulHandoff.answered.http, 429);
	assert.equal(w.__haulHandoff.answered.retryAfter, "180");
});
test("a missing folder is distinct from a malformed success", async () => {
	const w = page(async () => ({
		status: 404,
		clone: () => ({
			json: async () => {
				throw Error("missing");
			},
		}),
	}));
	await w.fetch(api);
	await setImmediate();
	assert.equal(w.__haulHandoff.answered.http, 404);
});
test("a late file supersedes an empty observation", async () => {
	let count = 0;
	const w = page(async () => response(count++ ? [file] : []));
	await w.fetch(api);
	await setImmediate();
	assert.equal(w.__haulFolderStage, "empty");
	await w.fetch(api);
	await setImmediate();
	assert.equal(w.__haulHandoff.files[0].url, file.link);
});
test("a complete browser report requires every duration", (t) => {
	const run = {
		version: "Example/1",
		launch_ms: 1,
		cold_total_ms: 2,
		warm_median_ms: 1,
		isolated_ok: true,
		download_ok: true,
		canvas_det: true,
		outer_ge_inner: true,
		webdriver: false,
	};
	assert.equal(compare(t, run).status, 0);
	for (const key of ["launch_ms", "cold_total_ms", "warm_median_ms"]) {
		assert.equal(compare(t, { ...run, [key]: null }).status, 2);
	}
});
test("paired batches preserve losses and separate profiles", async () => {
	const { summarize } = await import("./paired.mjs");
	const control = {
		browser_cpu_s: 4,
		app_cpu_s: 1,
		wall_s: 5,
		queue_p95_s: 1,
		peak_private_bytes: 100,
		requests: 3,
		timeouts: 0,
		outcomes: { a: "correct" },
	};
	const pair = {
		platform: "test",
		profile: "cold",
		browser_digest: "example",
		manifest: "fixture",
		control_sha: "before",
		candidate_sha: "after",
		block: 1,
		seed: 1,
		concurrency: 1,
		control,
		candidate: { ...control, browser_cpu_s: 2, timeouts: 1, outcomes: { a: "timeout" } },
	};
	const [cold, warm] = summarize([pair, { ...pair, block: 2 }, { ...pair, profile: "warm" }]);
	assert.equal(cold.lost.length, 2);
	assert.equal(cold.candidate.cpu_per_correct, null);
	assert.deepEqual(cold.delta.browser_cpu_s.interval95, [-2, -2]);
	assert.equal(warm.delta.wall_s.interval95, null);
	assert.throws(() => summarize([pair, pair]), /duplicate/);
});
