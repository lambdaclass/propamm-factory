import { realpathSync } from "node:fs";
import { resolve } from "node:path";

const ONLY_DIAGNOSTIC = "'only' and 'runOnly' require the --test-only command-line option.";

function samePath(a, b) {
  const ra = resolve(a);
  const rb = resolve(b);
  if (ra === rb) return true;
  try {
    return realpathSync(ra) === realpathSync(rb);
  } catch {
    return false;
  }
}

export default async function* gate(source) {
  const realPassedByFile = new Map();
  const enqueuedByFile = new Map();
  const completedByFile = new Map();
  const seenFiles = new Set();
  const summarizedFiles = new Set();
  const violations = [];
  let sawAggregateSummary = false;

  for await (const ev of source) {
    if (ev.type === "test:enqueue") {
      const d = ev.data;
      const entry = d.entryFile ?? d.file;
      if (entry) {
        const key = resolve(entry);
        seenFiles.add(key);
        if (d.entryFile) {
          enqueuedByFile.set(key, (enqueuedByFile.get(key) ?? 0) + 1);
        }
      }
    } else if (ev.type === "test:fail") {
      const d = ev.data;
      const entry = d.entryFile ?? d.file;
      if (entry) {
        const key = resolve(entry);
        seenFiles.add(key);
        if (d.entryFile) {
          completedByFile.set(key, (completedByFile.get(key) ?? 0) + 1);
        }
      }
      violations.push(`failed: ${d.name}`);
    } else if (ev.type === "test:pass") {
      const d = ev.data;
      const entry = d.entryFile ?? d.file;
      const key = entry ? resolve(entry) : null;
      if (key) {
        seenFiles.add(key);
        if (d.entryFile) {
          completedByFile.set(key, (completedByFile.get(key) ?? 0) + 1);
        }
      }
      if (d.skip !== undefined) {
        violations.push(`skipped: ${d.name}`);
      } else if (d.todo !== undefined) {
        violations.push(`todo: ${d.name}`);
      } else if (d.details?.type !== "suite") {
        const isSyntheticFile =
          d.nesting === 0 &&
          d.line === 1 &&
          d.column === 1 &&
          key !== null &&
          samePath(d.name, key);
        if (!isSyntheticFile && key !== null) {
          realPassedByFile.set(key, (realPassedByFile.get(key) ?? 0) + 1);
        }
      }
    } else if (ev.type === "test:diagnostic" && ev.data.message === ONLY_DIAGNOSTIC) {
      violations.push(`disallowed test.only: ${ev.data.entryFile ?? ev.data.file ?? ""}`);
    } else if (ev.type === "test:summary") {
      const d = ev.data;
      const entry = d.entryFile ?? d.file;
      if (entry) {
        summarizedFiles.add(resolve(entry));
      } else {
        sawAggregateSummary = true;
      }
      const c = d.counts;
      if (!d.success || c.failed > 0 || c.cancelled > 0 || c.skipped > 0 || c.todo > 0) {
        violations.push(
          `unclean summary (${entry ?? "aggregate"}): success=${d.success} failed=${c.failed} cancelled=${c.cancelled} skipped=${c.skipped} todo=${c.todo}`,
        );
      }
    }
  }

  if (!sawAggregateSummary) violations.push("missing aggregate test summary");
  if (seenFiles.size === 0) violations.push("no test files executed");
  for (const file of seenFiles) {
    if (!summarizedFiles.has(file)) {
      violations.push(`missing file summary (early exit?) in ${file}`);
    }
    const enq = enqueuedByFile.get(file) ?? 0;
    const done = completedByFile.get(file) ?? 0;
    if (enq !== done) {
      violations.push(`incomplete tests in ${file}: enqueued=${enq}, completed=${done}`);
    }
    if ((realPassedByFile.get(file) ?? 0) < 1) {
      violations.push(`no tests executed in ${file}`);
    }
  }

  if (violations.length > 0) {
    process.exitCode = 1;
    yield `TEST GATE FAILED:\n${violations.map((v) => `  - ${v}`).join("\n")}\n`;
  }
}
