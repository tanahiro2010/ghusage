const assert = require("node:assert/strict");
const { test } = require("node:test");

const {
  labelChanges,
  releaseLabel,
  runReleaseLabels,
  workspaceMajorVersion,
} = require("./release-labels.cjs");

test("maps feature titles to a minor release", () => {
  assert.equal(releaseLabel("feat: add a report", "", 1), "tagpr:minor");
  assert.equal(releaseLabel("feat(tui): add a view", "", 1), "tagpr:minor");
  assert.equal(releaseLabel("Feat(tui): add a view", "", 1), "tagpr:minor");
});

test("leaves other titles unlabelled", () => {
  assert.equal(releaseLabel("fix(sync): retry", "", 1), null);
  assert.equal(releaseLabel("perf: faster sync", "", 0), null);
  assert.equal(releaseLabel("feature: not a type", "", 1), null);
  assert.equal(releaseLabel("chore: release v0.3.1", "", 0), null);
  assert.equal(releaseLabel("feat:missing space", "", 1), null);
});

test("maps breaking changes to a major release from 1.0.0", () => {
  assert.equal(releaseLabel("feat!: drop a flag", "", 1), "tagpr:major");
  assert.equal(releaseLabel("fix(cli)!: rename an option", "", 2), "tagpr:major");
  assert.equal(
    releaseLabel("fix: rename an option", "Summary\n\nBREAKING CHANGE: --json is gone", 1),
    "tagpr:major",
  );
  assert.equal(
    releaseLabel("refactor: cache", "Text\r\nBREAKING-CHANGE: new schema\r\n", 1),
    "tagpr:major",
  );
});

test("maps breaking changes to a minor release while the version is 0.x", () => {
  assert.equal(releaseLabel("feat!: drop a flag", "", 0), "tagpr:minor");
  assert.equal(releaseLabel("fix: x", "BREAKING CHANGE: y", 0), "tagpr:minor");
});

test("ignores breaking-change text that is not a footer line", () => {
  assert.equal(releaseLabel("fix: x", "- [ ] Breaking change (CLI options)", 1), null);
  assert.equal(releaseLabel("fix: x", "Mentions BREAKING CHANGE: inline", 1), null);
  assert.equal(releaseLabel("fix: x", "<!--\nBREAKING CHANGE: example\n-->", 1), null);
});

test("reads the major version of the workspace package", () => {
  const toml = '[workspace]\nmembers = ["crates/*"]\n\n[workspace.package]\nversion = "0.3.0"\n';
  assert.equal(workspaceMajorVersion(toml), 0);
  assert.equal(workspaceMajorVersion(toml.replace("0.3.0", "12.0.1")), 12);
  assert.throws(() => workspaceMajorVersion('[package]\nversion = "1.0.0"\n'));
});

test("adds the new label and removes only the one the old title implied", () => {
  assert.deepEqual(labelChanges([], null, "tagpr:minor"), { add: ["tagpr:minor"], remove: [] });
  assert.deepEqual(labelChanges(["tagpr:minor"], "tagpr:minor", "tagpr:minor"), {
    add: [],
    remove: [],
  });
  assert.deepEqual(labelChanges(["bug", "tagpr:minor"], "tagpr:minor", null), {
    add: [],
    remove: ["tagpr:minor"],
  });
  assert.deepEqual(labelChanges(["tagpr:minor"], "tagpr:minor", "tagpr:major"), {
    add: ["tagpr:major"],
    remove: ["tagpr:minor"],
  });
  // A label added by hand to a fix stays when the title is edited.
  assert.deepEqual(labelChanges(["tagpr:minor"], null, null), { add: [], remove: [] });
  // A label removed by hand is not removed again.
  assert.deepEqual(labelChanges([], "tagpr:minor", null), { add: [], remove: [] });
});

const CARGO = '[workspace.package]\nversion = "0.3.0"\n';

function mockApi(pr, changes) {
  const calls = { add: [], remove: [] };
  const github = {
    rest: {
      issues: {
        addLabels: async (args) => calls.add.push(args),
        removeLabel: async (args) => calls.remove.push(args),
      },
    },
  };
  const context = {
    repo: { owner: "octo", repo: "ghusage" },
    payload: { pull_request: pr, changes },
  };
  return { calls, github, context };
}

function makePr({ title, body = "", labels = [], head = "feature", headRepoId = 7 }) {
  return {
    number: 42,
    title,
    body,
    labels: labels.map((name) => ({ name })),
    base: { ref: "dev", repo: { id: 7 } },
    head: { ref: head, repo: { id: headRepoId } },
  };
}

test("labels a new feature pull request", async () => {
  const { calls, github, context } = mockApi(makePr({ title: "feat: add a report" }));
  await runReleaseLabels({ github, context, cargoToml: CARGO });
  assert.deepEqual(calls.add, [
    { owner: "octo", repo: "ghusage", issue_number: 42, labels: ["tagpr:minor"] },
  ]);
  assert.equal(calls.remove.length, 0);
});

test("removes the label when the title stops being a feature", async () => {
  const { calls, github, context } = mockApi(
    makePr({ title: "fix: correct a count", labels: ["tagpr:minor", "documentation"] }),
    { title: { from: "feat: correct a count" } },
  );
  await runReleaseLabels({ github, context, cargoToml: CARGO });
  assert.equal(calls.add.length, 0);
  assert.deepEqual(calls.remove, [
    { owner: "octo", repo: "ghusage", issue_number: 42, name: "tagpr:minor" },
  ]);
});

test("never labels the tagpr release pull request", async () => {
  const { calls, github, context } = mockApi(
    makePr({ title: "feat!: release", head: "tagpr-from-v0.3.0" }),
  );
  await runReleaseLabels({ github, context, cargoToml: CARGO });
  assert.equal(calls.add.length, 0);
  assert.equal(calls.remove.length, 0);
});

test("labels a fork branch named like the release branch", async () => {
  const { calls, github, context } = mockApi(
    makePr({ title: "feat: x", head: "tagpr-from-v0.3.0", headRepoId: 99 }),
  );
  await runReleaseLabels({ github, context, cargoToml: CARGO });
  assert.equal(calls.add.length, 1);
});
