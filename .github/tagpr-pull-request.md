chore: release {{.NextVersion}}

Merging this pull request tags {{.NextVersion}} on `dev` and creates a draft GitHub Release. Nothing is published until the draft release is published.

- The version is a patch bump unless this pull request has the `tagpr:minor` or `tagpr:major` label. After changing a label, run the `tagpr` workflow on `dev` (Actions > tagpr > Run workflow) so the version files are rewritten.
- Merge with **Squash and merge**.
- Before publishing the draft release, add the Performance section with measured numbers (see CONTRIBUTING.md).

---
{{.Changelog}}
