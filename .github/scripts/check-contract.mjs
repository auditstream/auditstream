// Compares the commands, options, option values and exit codes of the CLI with those of another
// commit. A pull request that removes one must be marked breaking, and one that adds one additive
// or breaking. Changes of wording need nothing.
//
// Usage: TITLE=... BODY=... node check-contract.mjs <git revision to compare with>
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";

const SNAPSHOTS = "crates/auditstream/tests/it/snapshots";
const HELP = {
  "": "it__cli__help_output_matches_snapshot.snap",
  export: "it__export__export_help_matches_snapshot.snap",
  history: "it__history__history_help_matches_snapshot.snap",
  init: "it__init__init_help_matches_snapshot.snap",
  status: "it__status__status_help_matches_snapshot.snap",
  verify: "it__verify__verify_help_matches_snapshot.snap",
};
const EXIT_CODES = "docs/reference/exit-codes.md";

const revision = process.argv[2];
if (revision === undefined) {
  throw new Error("usage: check-contract.mjs <git revision>");
}
// git by path, so that PATH cannot replace it.
const ours = (path) => readFileSync(path, "utf8");
const theirs = (path) =>
  execFileSync("/usr/bin/git", ["show", `${revision}:${path}`], { encoding: "utf8" });

/** Every promise of the CLI: "export --format", "export --format=csv", "command verify", "exit code 1". */
function contract(read) {
  const promises = new Set();
  for (const [command, file] of Object.entries(HELP)) {
    let section = "";
    let option = "";
    for (const line of read(`${SNAPSHOTS}/${file}`).split("\n")) {
      section = /^(\w+):$/.exec(line)?.[1] ?? section;
      if (section === "Commands") {
        const name = /^ {2}([a-z][a-z-]*) /.exec(line)?.[1];
        if (name !== undefined && name !== "help") promises.add(`command ${name}`);
      } else if (section === "Options") {
        option = /^ {2,6}(?:-\w, )?(--[a-z-]+)/.exec(line)?.[1] ?? option;
        if (option === "") continue;
        promises.add(`${command} ${option}`.trim());
        const short = /^ {2,6}(-\w), --/.exec(line)?.[1];
        if (short !== undefined) promises.add(`${command} ${short}`.trim());
        const values = /\[possible values: ([^\]]+)\]/.exec(line)?.[1].split(", ") ?? [];
        for (const value of values) promises.add(`${command} ${option}=${value}`.trim());
      }
    }
  }
  for (const [, code] of read(EXIT_CODES).matchAll(/^\| `(\d+)` \|/gm)) {
    promises.add(`exit code ${code}`);
  }
  // A format that this script cannot read must not look like a CLI without promises.
  if (promises.size < 40) throw new Error(`read only ${promises.size} promises`);
  return promises;
}

const before = contract(theirs);
const after = contract(ours);
const removed = [...before].filter((promise) => !after.has(promise));
const added = [...after].filter((promise) => !before.has(promise));
console.log(`${after.size} promises, ${removed.length} removed, ${added.length} added`);

const section = /^## Engine contract impact$([\s\S]*?)(?=^## |$(?![\s\S]))/m.exec(
  (process.env.BODY ?? "").replaceAll("\r", ""),
)?.[1];
const ticked = [...(section ?? "").matchAll(/^- \[[xX]\] (none|additive|breaking)$/gm)].map(
  ([, impact]) => impact,
);
const problems = [];
if (ticked.length > 1) {
  problems.push("tick one box in the section Engine contract impact of the pull request");
}
if (removed.length > 0 && ticked[0] !== "breaking") {
  problems.push(`mark the pull request breaking, it removes: ${removed.join(", ")}`);
}
if (added.length > 0 && !["additive", "breaking"].includes(ticked[0])) {
  problems.push(`mark the pull request additive or breaking, it adds: ${added.join(", ")}`);
}
if (ticked[0] === "breaking" && !/^[a-z]+(\([^)]+\))?!: /.test(process.env.TITLE ?? "")) {
  problems.push('add "!" before the colon of the title');
}
for (const problem of problems) console.error(`::error::${problem}, then run this job again`);
process.exitCode = problems.length > 0 ? 1 : 0;
