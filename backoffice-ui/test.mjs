import { execFileSync } from "node:child_process";
import { readdirSync } from "node:fs";

const files = readdirSync("js")
  .filter((f) => f.endsWith(".test.js"))
  .sort()
  .map((f) => `js/${f}`);

if (files.length === 0) {
  console.error("no *.test.js files found under js/");
  process.exit(1);
}

const count = (out, label) => {
  const m = out.match(new RegExp(`^# ${label} (\\d+)$`, "m"));
  return m ? Number(m[1]) : null;
};

let ok = true;
for (const file of files) {
  let out = "";
  let exitedZero = true;
  try {
    out = execFileSync(process.execPath, ["--test-reporter=tap", file], {
      encoding: "utf8",
    });
  } catch (err) {
    out = `${err.stdout ?? ""}${err.stderr ?? ""}`;
    exitedZero = false;
  }
  process.stdout.write(out);
  const pass = count(out, "pass");
  const clean = ["fail", "skipped", "cancelled", "todo"].every((k) => count(out, k) === 0);
  if (!exitedZero || pass === null || pass < 1 || !clean) {
    console.error(`${file}: expected exit 0, >=1 pass, and 0 fail/skipped/cancelled/todo`);
    ok = false;
  }
}

if (!ok) process.exit(1);
