# Changesets

Add one Markdown file here for each change that should appear in an rsim release.
Use a unique, descriptive filename such as `calibration-scope.md`:

```markdown
---
rsim: minor
---

Add calibration scope to the run report so callers can distinguish replay and live results.
```

- **patch**: fixes and small user-visible improvements.
- **minor**: backward-compatible features.
- **major**: breaking CLI, spec, or report changes.

Describe the change from the user's perspective. Notes may use multiple paragraphs.
Use absolute URLs for links so they also work in the Version Packages PR description.
Skip fragments for changes that don't need to ship, such as CI-only maintenance.

The workspace has one release version, shared by the CLI, runner and generated
npm packages. These notes follow the Changesets format for the `rsim` release;
don't run the npm Changesets CLI here. See [Releasing rsim](../docs/releasing.md).
