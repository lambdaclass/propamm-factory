import { realpathSync } from "node:fs";
import { resolve } from "node:path";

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
  const seenFiles = new Set();
  const violations = [];
  let sawSummary = false;

  for await (const ev of source) {
    if (ev.type === "test:fail") {
      violations.push(`failed: ${ev.data.name}`);
    } else if (ev.type === "test:pass") {
      const d = ev.data;
      const file = d.file ? resolve(d.file) : null;
      if (file) seenFiles.add(file);
      if (d.skip !== undefined) {
        violations.push(`skipped: ${d.name}`);
      } else if (d.todo !== undefined) {
        violations.push(`todo: ${d.name}`);
      } else if (d.details?.type !== "suite") {
        const isSyntheticFile =
          d.nesting === 0 &&
          d.line === 1 &&
          d.column === 1 &&
          file !== null &&
          samePath(d.name, file);
        if (!isSyntheticFile && file !== null) {
          realPassedByFile.set(file, (realPassedByFile.get(file) ?? 0) + 1);
        }
      }
    } else if (
      ev.type === "test:diagnostic" &&
      typeof ev.data.message === "string" &&
      ev.data.message.includes("--test-only")
    ) {
      violations.push(`disallowed test.only: ${ev.data.file ?? ""}`);
    } else if (ev.type === "test:summary") {
      sawSummary = true;
      const c = ev.data.counts;
      if (!ev.data.success || c.failed > 0 || c.cancelled > 0 || c.skipped > 0 || c.todo > 0) {
        violations.push(
          `unclean summary: success=${ev.data.success} failed=${c.failed} cancelled=${c.cancelled} skipped=${c.skipped} todo=${c.todo}`,
        );
      }
    }
  }

  if (!sawSummary) violations.push("missing test summary");
  if (seenFiles.size === 0) violations.push("no test files executed");
  for (const file of seenFiles) {
    if ((realPassedByFile.get(file) ?? 0) < 1) {
      violations.push(`no tests executed in ${file}`);
    }
  }

  if (violations.length > 0) {
    process.exitCode = 1;
    yield `TEST GATE FAILED:\n${violations.map((v) => `  - ${v}`).join("\n")}\n`;
  }
}
