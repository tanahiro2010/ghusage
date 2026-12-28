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

// The automation owns both labels while a pull request is open: they always
// follow the latest title and body, whatever order the runs finish in.
function labelChanges(current, nextLabel) {
  const add = nextLabel && !current.includes(nextLabel) ? [nextLabel] : [];
  const remove = [MINOR, MAJOR].filter((name) => name !== nextLabel && current.includes(name));
  return { add, remove };
}

function workspaceMajorVersion(cargoToml) {
  const section = cargoToml.split(/^\[workspace\.package\]$/m)[1] ?? "";
  const match = section.match(/^version = "(\d+)\./m);
  if (!match) throw new Error("workspace.package version not found in Cargo.toml");
  return Number(match[1]);
}

async function runReleaseLabels({ github, context, cargoToml }) {
  const { owner, repo } = context.repo;
  // The event payload can be stale when the title is edited again quickly.
  const { data: pr } = await github.rest.pulls.get({
    owner,
    repo,
    pull_number: context.payload.pull_request.number,
  });
  // Labels on merged pull requests stay as maintainers adjust them.
  if (pr.state !== "open" || isReleasePullRequest(pr)) return { add: [], remove: [] };

  const nextLabel = releaseLabel(pr.title, pr.body, workspaceMajorVersion(cargoToml));
  const current = pr.labels.map((label) => label.name);
  const { add, remove } = labelChanges(current, nextLabel);

  for (const name of remove) {
    try {
      await github.rest.issues.removeLabel({ owner, repo, issue_number: pr.number, name });
    } catch (error) {
      if (error.status !== 404) throw error;
    }
  }
  if (add.length > 0) {
    await github.rest.issues.addLabels({ owner, repo, issue_number: pr.number, labels: add });
  }
  return { add, remove };
}

module.exports = { labelChanges, releaseLabel, runReleaseLabels, workspaceMajorVersion };
