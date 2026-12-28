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

test("adds the label the title implies and removes the other one", () => {
  assert.deepEqual(labelChanges([], "tagpr:minor"), { add: ["tagpr:minor"], remove: [] });
  assert.deepEqual(labelChanges(["tagpr:minor"], "tagpr:minor"), { add: [], remove: [] });
  assert.deepEqual(labelChanges(["bug", "tagpr:minor"], null), {
    add: [],
    remove: ["tagpr:minor"],
  });
  assert.deepEqual(labelChanges(["tagpr:minor", "tagpr:major"], "tagpr:major"), {
    add: [],
    remove: ["tagpr:minor"],
  });
  assert.deepEqual(labelChanges(["bug"], null), { add: [], remove: [] });
});

const CARGO = '[workspace.package]\nversion = "0.3.0"\n';

function makePr({ title, body = "", labels = [], head = "feature", headRepoId = 7, state = "open" }) {
  return {
    number: 42,
    state,
    title,
    body,
    labels: labels.map((name) => ({ name })),
    base: { ref: "dev", repo: { id: 7 } },
    head: { ref: head, repo: { id: headRepoId } },
  };
}

// `latest` is what the API returns; `payload` is the possibly stale event.
function mockApi(latest, { payload = latest, removeStatus } = {}) {
  const calls = { add: [], remove: [], get: [] };
  const github = {
    rest: {
      pulls: {
        get: async (args) => {
          calls.get.push(args);
          return { data: latest };
        },
      },
      issues: {
        addLabels: async (args) => calls.add.push(args),
        removeLabel: async (args) => {
          calls.remove.push(args);
          if (removeStatus) throw Object.assign(new Error("failed"), { status: removeStatus });
        },
      },
    },
  };
  const context = {
    repo: { owner: "octo", repo: "ghusage" },
    payload: { pull_request: payload },
  };
  return { calls, github, context };
}

test("labels a new feature pull request", async () => {
  const { calls, github, context } = mockApi(makePr({ title: "feat: add a report" }));
  await runReleaseLabels({ github, context, cargoToml: CARGO });
  assert.deepEqual(calls.get, [{ owner: "octo", repo: "ghusage", pull_number: 42 }]);
  assert.deepEqual(calls.add, [
    { owner: "octo", repo: "ghusage", issue_number: 42, labels: ["tagpr:minor"] },
  ]);
  assert.equal(calls.remove.length, 0);
});

test("removes the label when the title stops being a feature", async () => {
  const { calls, github, context } = mockApi(
    makePr({ title: "fix: correct a count", labels: ["tagpr:minor", "documentation"] }),
  );
  await runReleaseLabels({ github, context, cargoToml: CARGO });
  assert.equal(calls.add.length, 0);
  assert.deepEqual(calls.remove, [
    { owner: "octo", repo: "ghusage", issue_number: 42, name: "tagpr:minor" },
  ]);
});

test("uses the latest pull request, not the stale event payload", async () => {
  // Opened as `feat: x`, retitled to `fix: x` before the first run added the label.
  const { calls, github, context } = mockApi(
    makePr({ title: "fix: x", labels: ["tagpr:minor"] }),
    { payload: makePr({ title: "fix: x", labels: [] }) },
  );
  await runReleaseLabels({ github, context, cargoToml: CARGO });
  assert.equal(calls.add.length, 0);
  assert.equal(calls.remove.length, 1);
  assert.equal(calls.remove[0].name, "tagpr:minor");
});

test("uses the latest title when the payload still has the old one", async () => {
  const { calls, github, context } = mockApi(makePr({ title: "feat: x" }), {
    payload: makePr({ title: "fix: x" }),
  });
  await runReleaseLabels({ github, context, cargoToml: CARGO });
  assert.equal(calls.add[0].labels[0], "tagpr:minor");
});

test("treats a label that is already gone as removed", async () => {
  const { calls, github, context } = mockApi(
    makePr({ title: "fix: x", labels: ["tagpr:minor"] }),
    { removeStatus: 404 },
  );
  const result = await runReleaseLabels({ github, context, cargoToml: CARGO });
  assert.deepEqual(result, { add: [], remove: ["tagpr:minor"] });
  assert.equal(calls.remove.length, 1);
});

test("reports other failures to remove a label", async () => {
  const { github, context } = mockApi(makePr({ title: "fix: x", labels: ["tagpr:minor"] }), {
    removeStatus: 403,
  });
  await assert.rejects(runReleaseLabels({ github, context, cargoToml: CARGO }), /failed/);
});

test("leaves labels on closed pull requests alone", async () => {
  const { calls, github, context } = mockApi(
    makePr({ title: "fix: x", labels: ["tagpr:minor"], state: "closed" }),
  );
  await runReleaseLabels({ github, context, cargoToml: CARGO });
  assert.equal(calls.add.length + calls.remove.length, 0);
});

test("never labels the tagpr release pull request", async () => {
  const { calls, github, context } = mockApi(
    makePr({ title: "feat!: release", head: "tagpr-from-v0.3.0" }),
  );
  await runReleaseLabels({ github, context, cargoToml: CARGO });
  assert.equal(calls.add.length + calls.remove.length, 0);
});

test("labels a fork branch named like the release branch", async () => {
  const { calls, github, context } = mockApi(
    makePr({ title: "feat: x", head: "tagpr-from-v0.3.0", headRepoId: 99 }),
  );
  await runReleaseLabels({ github, context, cargoToml: CARGO });
  assert.equal(calls.add.length, 1);
});
