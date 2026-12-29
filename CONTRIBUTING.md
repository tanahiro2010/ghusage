# Contributing

[日本語](./CONTRIBUTING.JA.md)

## Pull requests

- Open pull requests against `dev`, the only long-lived branch.
- Stacked pull requests are not used in this repository. Do not set a pull
  request's base to another unmerged feature branch. If work depends on an
  open pull request, wait for it to merge into `dev`, then update your branch
  from `dev` and open the dependent pull request against `dev`.
- Keep each pull request focused on one cohesive change. Split unrelated work
  into separate pull requests.

## Choosing a merge method

Use **Squash and merge by default**. It records the pull request as one commit
and keeps temporary implementation and review-fix commits out of `dev`.

Use **Create a merge commit** only when preserving the pull request's
individual commits is useful for understanding or reverting the history. Each
commit to be preserved must:

- represent a complete, independently meaningful change;
- use a [Conventional Commit](https://www.conventionalcommits.org/) message;
- pass the relevant build and tests on its own.

The release pull request (below) is also merged with **Squash and merge**.

Commit count is a prompt to review and curate history, not an automatic merge
method selector:

- **1–2 commits:** Squash and merge is the normal choice.
- **3–5 commits:** review whether each commit is independently useful. Use
  interactive rebase to combine temporary or overlapping commits before
  choosing a merge method.
- **6 or more commits:** curate the series with interactive rebase before
  merge. Use a merge commit only if the resulting commits all meet the criteria
  above; otherwise squash.

Do not use GitHub's **Rebase and merge**. It rewrites commit SHAs, making
references from reviews and pull request descriptions harder to follow.

Large diffs are a reason to consider splitting a pull request, not a reason by
themselves to preserve its commits. The automated pull request comment flags
20 or more changed files or 1,000 or more changed lines as a prompt to review
the scope. These are advisory thresholds and include generated and lock files.

The automated comment checks the base branch, commit count, commit message
format, obvious temporary commit markers, and diff size. It cannot determine
whether a commit is independently meaningful or whether its tests pass alone;
contributors and maintainers make the final choice.

## Releases

Releases are prepared by [tagpr](https://github.com/Songmu/tagpr). After every
push to `dev`, it opens or updates one release pull request from a
`tagpr-from-vX.Y.Z` branch into `dev`. The pull request raises the version in
the `Cargo.toml` files and `Cargo.lock` (`scripts/set-version.sh`) and adds
the generated notes to `CHANGELOG.md`. It runs every test on every OS, the
release builds and the benchmarks against the previous release.

tagpr creates and updates the pull request with the workflow's
`GITHUB_TOKEN`, so its workflow runs wait for a maintainer to approve them
(**Approve and run** on the pull request). Approve them again after every
update.

To release:

1. Check the version. tagpr proposes a patch release unless a pull request
   merged since the last release has the `tagpr:minor` or `tagpr:major`
   label. These labels are applied automatically from the pull request title
   and body: `feat` gives `tagpr:minor`, and a breaking change (`type!:` or a
   `BREAKING CHANGE:` footer) gives `tagpr:major`, or `tagpr:minor` while the
   version is 0.x. Release 1.0.0 by adding `tagpr:major` by hand. While a
   pull request is open, its labels are reset to match the title whenever the
   title or body is edited. Adjust them by hand on the merged pull requests or
   on the release pull request; then run the `tagpr` workflow on `dev` (Actions > tagpr > Run
   workflow) so the version files are rewritten. Do not edit the version by
   hand; the internal dependency versions and `Cargo.lock` must change with
   it.
2. Approve the workflow runs on the release pull request and merge it with
   **Squash and merge** once the `required checks` check passes. tagpr tags the merge commit `vX.Y.Z`, creates a **draft** GitHub
   Release with the generated notes, and builds and verifies the release
   artifacts from the tag in the same run.
3. Edit the draft release. Every release has a hand-written Performance
   section with measured numbers (before and after, how they were measured).
   The benchmark comment on the release pull request is a starting point.
4. Publish the release. This publishes the npm packages that tagpr built
   from the tag through the `npm` environment and deploys the documentation
   site. If those build artifacts have expired, the tag is built again
   first. Nothing is published before this step.

To retry a failed npm publish, run the Release workflow manually on the tag
with **Publish to npm** checked. To approve every publish before it starts,
add required reviewers to the `npm` environment. To redeploy the documentation, run the Docs
workflow manually on the latest release tag.
