chore: release {{.NextVersion}}

Merging this pull request tags {{.NextVersion}} on `dev` and creates a draft GitHub Release. Nothing is published until the draft release is published.

- The version is a patch bump unless this pull request has the `tagpr:minor` or `tagpr:major` label. tagpr adds them from the merged pull requests, which are labelled automatically from their titles. After changing a label by hand, run the `tagpr` workflow on `dev` (Actions > tagpr > Run workflow) so the version files are rewritten.
- Workflow runs on this pull request wait for approval (**Approve and run**) after every update. Merge with **Squash and merge** once `required checks` passes.
- Before publishing the draft release, add the Performance section with measured numbers (see CONTRIBUTING.md).

---
{{.Changelog}}
