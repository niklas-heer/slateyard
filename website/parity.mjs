// Compare the simulated workflow with a local daemon in a disposable Git repository.
import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, rmSync, realpathSync } from "node:fs";
import { join, resolve } from "node:path";
import { threads } from "./public/demo.js";

const binary = resolve(process.argv[2] || "target/debug/slateyard");
const home = realpathSync(mkdtempSync("/tmp/slateyard-site-"));
const repo = join(home, "dayline");
const env = {
  HOME: home, PATH: process.env.PATH, GIT_CONFIG_NOSYSTEM: "1",
  XDG_DATA_HOME: join(home, "data"), SLATEYARD_SOCKET: join(home, "board.sock"),
};
const opts = (cwd) => ({ cwd, env, encoding: "utf8", timeout: 10000 });
const git = (cwd, ...args) => execFileSync("git", args, opts(cwd)).trim();
function cli(cwd, ...args) {
  const cmd = spawnSync(binary, ["--json", ...args.map(String)], opts(cwd));
  // A claim carries a proof. Never print its output, even on failure.
  assert.equal(cmd.status, 0, "CLI failed at " + args[0]);
  return JSON.parse(cmd.stdout);
}
try {
  git(home, "init", "-q", "--initial-branch=main", repo);
  git(repo, "-c", "user.name=Demo", "-c", "user.email=demo@example.org",
    "commit", "-qm", "Start Dayline", "--allow-empty");
  const head = git(repo, "rev-parse", "HEAD");
  cli(repo, "init", "--no-skill");
  const worktrees = [];
  for (const { number, title } of threads)
    assert.equal(cli(repo, "thread", "new", title).thread.number, number);
  for (const { number, agent } of threads) {
    const { worktree } = cli(repo, "claim", number, "--agent", agent);
    assert.ok(worktree.path.startsWith(home + "/"));
    assert.match(worktree.branch, new RegExp("^slateyard/" + number + "-[0-9A-Z]{26}$"));
    assert.equal(git(worktree.path, "branch", "--show-current"), worktree.branch);
    worktrees.push(worktree.path);
  }
  assert.equal(new Set(worktrees).size, 2);
  assert.equal(cli(repo, "status").active.length, 2);
  cli(worktrees[1], "post", 2, "question", "--data", JSON.stringify({
    text: "How should the station show departure times?", to: "human", choices: ["24-hour", "12-hour"],
  }));
  cli(repo, "post", 2, "note", "--agent", "human", "--data",
    JSON.stringify({ text: "24-hour", to: "kite" }));
  for (const { number, commit, tests } of threads) {
    const cwd = worktrees[number - 1];
    cli(cwd, "post", number, "result", "--data",
      JSON.stringify({ commit, tests_passed: tests, tests_failed: 0 }));
    cli(cwd, "post", number, "handoff", "--data", JSON.stringify({ summary: "Ready for review" }));
    cli(cwd, "release", "--done");
    const detail = cli(repo, "show", number);
    assert.equal(detail.thread.state, "done");
    assert.deepEqual(detail.cards.map((card) => card.card_type),
      number === 2 ? ["question", "note", "result", "handoff"] : ["result", "handoff"]);
  }
  assert.equal(cli(repo, "status").active.length, 0);
  assert.equal(git(repo, "rev-parse", "HEAD"), head);
  console.log("CLI verified two isolated worktrees, a question and reply, results, handoffs and lease releases.");
} finally {
  if (existsSync(env.SLATEYARD_SOCKET))
    spawnSync(binary, ["--no-auto-start", "daemon", "stop"], opts(home));
  rmSync(home, { recursive: true, force: true });
}
