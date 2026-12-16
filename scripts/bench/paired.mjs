// Each input row is one matched pair of batches. Resample complete pairs,
// keeping failure outcomes and cost in the same sampling unit.
import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";
import assert from "node:assert/strict";

const metrics = [
	"browser_cpu_s",
	"app_cpu_s",
	"wall_s",
	"queue_p95_s",
	"peak_private_bytes",
	"requests",
	"timeouts",
];
function median(xs) {
	const ordered = xs.toSorted((a, b) => a - b);
	const mid = Math.floor(xs.length / 2);
	return xs.length % 2 ? ordered[mid] : (ordered[mid - 1] + ordered[mid]) / 2;
}
export function summarize(pairs, seed = 42) {
	assert(Array.isArray(pairs) && pairs.length > 0, "empty input");
	const strata = new Map();
	const seen = new Set();
	for (const pair of pairs) {
		const keys = ["platform", "profile", "browser_digest", "manifest", "control_sha", "candidate_sha"];
		for (const key of keys) assert(typeof pair[key] === "string" && pair[key].trim(), key);
		assert(Number.isSafeInteger(pair.concurrency) && pair.concurrency > 0);
		assert(Number.isSafeInteger(pair.seed) && Number.isSafeInteger(pair.block));
		const stratum = JSON.stringify([...keys.map((key) => pair[key]), pair.concurrency]);
		const identity = JSON.stringify([stratum, pair.block]);
		assert(!seen.has(identity), "duplicate block");
		seen.add(identity);
		for (const run of [pair.control, pair.candidate]) {
			for (const key of metrics) assert(Number.isFinite(run[key]) && run[key] >= 0, key);
			for (const key of ["requests", "timeouts", "peak_private_bytes"])
				assert(Number.isSafeInteger(run[key]), key);
			assert(run.outcomes && Object.keys(run.outcomes).length);
			const statuses = Object.values(run.outcomes);
			assert(statuses.every((v) => ["correct", "incorrect", "timeout", "error"].includes(v)));
			assert.equal(statuses.filter((v) => v === "timeout").length, run.timeouts);
		}
		assert.deepEqual(
			Object.keys(pair.control.outcomes).sort(),
			Object.keys(pair.candidate.outcomes).sort(),
			"unmatched fixtures",
		);
		if (!strata.has(stratum)) strata.set(stratum, []);
		strata.get(stratum).push(pair);
	}
	const random = () => (seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0) / 4294967296;
	return Array.from(strata, ([key, rows]) => {
		const result = { stratum: JSON.parse(key), blocks: rows.length, lost: [], gained: [], delta: {} };
		for (const { control, candidate, block } of rows) {
			for (const [id, status] of Object.entries(control.outcomes)) {
				const before = status === "correct",
					after = candidate.outcomes[id] === "correct";
				if (before !== after) result[before ? "lost" : "gained"].push({ block, id });
			}
		}
		for (const side of ["control", "candidate"]) {
			const runs = rows.map((row) => row[side]);
			const outcomes = runs.flatMap((r) => Object.values(r.outcomes));
			const correct = outcomes.filter((v) => v === "correct").length;
			const cpu = runs.reduce((sum, r) => sum + r.browser_cpu_s + r.app_cpu_s, 0);
			result[side] = {
				attempts: outcomes.length,
				correct,
				cpu_per_attempt: cpu / outcomes.length,
				cpu_per_correct: correct ? cpu / correct : null,
			};
		}
		for (const metric of metrics) {
			const differences = rows.map((row) => row.candidate[metric] - row.control[metric]);
			const draws = Array.from({ length: 2000 }, () =>
				median(differences.map(() => differences[Math.floor(random() * rows.length)])),
			).sort((a, b) => a - b);
			result.delta[metric] = {
				median: median(differences),
				interval95: rows.length < 2 ? null : [draws[49], draws[1949]],
			};
		}
		return result;
	});
}
if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
	console.log(
		JSON.stringify(
			summarize(JSON.parse(readFileSync(process.argv[2], "utf8").replace(/^\uFEFF/, ""))),
			null,
			2,
		),
	);
}
