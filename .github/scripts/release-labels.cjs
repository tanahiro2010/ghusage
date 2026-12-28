const { isReleasePullRequest } = require("./pr-guidance.cjs");

const MINOR = "tagpr:minor";
const MAJOR = "tagpr:major";

function isBreaking(title, body) {
  if (/^[a-z]+(\([^)]*\))?!: /i.test(title)) return true;
  const text = (body ?? "").replace(/<!--[\s\S]*?-->/g, "");
  return /^BREAKING[ -]CHANGE: /m.test(text);
}

// While the version is 0.x, a breaking change bumps the minor version, so it
// cannot jump to 1.0.0 by accident. 1.0.0 is chosen by hand.
function releaseLabel(title, body, majorVersion) {
  if (isBreaking(title, body)) return majorVersion === 0 ? MINOR : MAJOR;
  if (/^feat(\([^)]*\))?: /i.test(title)) return MINOR;
  return null;
}

// Only removes a label the previous title or body implied, so a label added by
// hand stays until the change it describes is edited away.
function labelChanges(current, previousLabel, nextLabel) {
  const add = nextLabel && !current.includes(nextLabel) ? [nextLabel] : [];
  const remove =
    previousLabel && previousLabel !== nextLabel && current.includes(previousLabel)
      ? [previousLabel]
      : [];
  return { add, remove };
}

function workspaceMajorVersion(cargoToml) {
  const section = cargoToml.split(/^\[workspace\.package\]$/m)[1] ?? "";
  const match = section.match(/^version = "(\d+)\./m);
  if (!match) throw new Error("workspace.package version not found in Cargo.toml");
  return Number(match[1]);
}

async function runReleaseLabels({ github, context, cargoToml }) {
  const pr = context.payload.pull_request;
  if (isReleasePullRequest(pr)) return { add: [], remove: [] };

  const { owner, repo } = context.repo;
  const majorVersion = workspaceMajorVersion(cargoToml);
  const changes = context.payload.changes ?? {};
  const previousLabel = releaseLabel(
    changes.title?.from ?? pr.title,
    changes.body?.from ?? pr.body,
    majorVersion,
  );
  const nextLabel = releaseLabel(pr.title, pr.body, majorVersion);
  const current = pr.labels.map((label) => label.name);
  const { add, remove } = labelChanges(current, previousLabel, nextLabel);

  for (const name of remove) {
    await github.rest.issues.removeLabel({ owner, repo, issue_number: pr.number, name });
  }
  if (add.length > 0) {
    await github.rest.issues.addLabels({ owner, repo, issue_number: pr.number, labels: add });
  }
  return { add, remove };
}

module.exports = { labelChanges, releaseLabel, runReleaseLabels, workspaceMajorVersion };
