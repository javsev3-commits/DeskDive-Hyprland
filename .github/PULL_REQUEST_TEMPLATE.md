## Related Issue (optional)

<!-- Direct PRs for bug fixes, platform support, model adapters, tests, and docs do not require a prior issue. -->
<!-- For large features, new dependencies, or core trait changes, link the issue or Discussion if one exists (e.g., Fixes #123). -->
Issue: 

## Summary

<!-- What changed and why? Keep each PR focused on a single concern. -->

## Verification

- **Real hardware / repro** (OS, display/compositor, before vs. after result):
- **Automated checks** (`cargo fmt --all --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked`):
- **Unverified** (anything you could not test on your machine):

## AI Assistance

<!-- AI-assisted and AI-written code is welcome. Write "None", or briefly note the tool/model used and what was tested. -->

## Checklist

- [ ] Change stays focused on a single concern; any core trait, safety-gate, or new-dependency trade-offs (including binary-size impact) are explained above.
- [ ] I ran the required local checks (`fmt`, `clippy`, `test`) and verified the changed behavior (with real hardware/repro results above).
- [ ] If AI tools were used, I disclosed the tool/workflow above.
- [ ] *(Optional)* I also reviewed the full diff line by line myself.
- [ ] Diff contains no secrets, unrelated formatting/refactors, or license-incompatible dependencies (`MIT OR Apache-2.0`).
