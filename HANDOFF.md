# Unfinished work

## Fixes and investigations

- Replace `window.prompt`/`alert` in `web/src/editor/emoji-picker.ts` shortcode rename:
  they do not work in the macOS app. The note-delete dialog fix does not cover this path.
- Triage the dependency security advisories. The last recorded audit reported 29,
  including 3 critical; DOMPurify 3.4.15's IN_PLACE advisory was reported reachable through
  Mermaid strict mode. Verify current dependencies and exposure; the SVG second-pass
  sanitizer is not evidence that the advisory is resolved.
- Fix `Workspace.svelte`'s unhandled graph lazy-import failure.
- Investigate the packaged app's 256-file soft limit under Finder with many vaults;
  the test recipes raise their limit, but the app does not.
- Fix `scripts/full-test-test.py`'s stale Chromium-only installation expectation.
- Add deterministic coverage for `delete_inside`'s bounded DirectoryNotEmpty retry.
- Add a desktop Playwright fixture/spec; desktop picker/connect/disconnect checks have
  relied on temporary manual browser probes.
- Investigate full-run E2E failures. Latest user-run result (2026-11-14): **118 failed,
  731 passed**; 111 failures are Linux-only folder cases run on macOS. The remaining
  seven passed alone: bookmarks (desktop), create (WebKit), date-mentions and
  folder-actions (mobile), branding (mobile), conflicts and theme (WebKit). The last
  three reported an aborted workspace-state PUT; determine whether save handling or
  test synchronization is wrong. Isolated passes do not close these failures.
- Fix mobile `block-selection.spec.ts:274` ("Shift-click in just left of a line's first
  glyph"): it fails on unmodified `6a58743` (2026-12-01).
- Investigate `offline.spec.ts:96` showing heading `Projects/Roadmap` instead of `Roadmap`
  (desktop and mobile) when it runs in a batch with the conflicts/block specs. It passes alone.
- Investigate previously intermittent `workspace`, `pwa-refresh` and WebKit `conflicts`;
  make repeat fixtures independent (`home`, `conflicts`, `pwa-refresh`, and historically
  `tables`). Do not revive the resolved block-selection reconnect bug as an open item.
- Cover folder-fixture cleanup when Playwright SIGKILLs a worker; exit cleanup cannot run.
- Capture the first backtrace if the unreproduced sync registry lock-poison panic returns;
  do not clear poison or delete replicas. Existing false-conflict callouts need review.
- Fix the flaky `crates/mb-server/tests/replica.rs`: about 3 in 8 runs fail one of
  `creating_a_recovered_note_again_puts_it_back_where_it_was_and_syncs_it` (:748),
  `a_recovered_note_stays_out_of_sync_without_its_bookkeeping` (:377) or
  `media_added_here_reaches_upstream_before_the_note_that_shows_it` (:865). Reproduced on
  unmodified `626b66d` (2026-11-30), so not caused by the held-note retry change.
- Investigate the unexplained mobile quick-switcher hang after leaving unsent diagram
  edits. The perf harness waits for Markdown persistence, masking the trigger; prior
  evidence is in `local/debug/perf-mobile-switch.mts` and sync/perf logs.

## Pending validation

- Rebuild/install the desktop app (`make desktop-build`) and verify note deletion in the
  real Tauri window. Playwright WebKit passed; the installed app was not rebuilt.
  Also exercise external links, offline edit/reconnect, media inserted offline, PDFs and
  drawings, and S3-backed media. Rust coverage is not native-window verification.
- Rebuild the desktop app and retry the user's held `work.md` (personal vault, held
  `refused` on 2026-11-30) from the tree's **Retry sync** (§7.6.10). Its original 4xx was
  never recorded, so the retry's answer is the first evidence of why it was refused. The
  `unsynced.spec.ts` browser check stubs the app's offline routes; the real window is
  unverified.
- Dispatch the desktop package workflow and validate Linux/Windows builds and clean
  installations; these legs and clean-machine installs remain unproven (§7.6.1).
- Sign in the desktop app through the development authentik (device sign-in, §6.8.1) and
  confirm it returns to the approval page. Browser sign-in, linking, group grants and
  `password_login = false` were confirmed against authentik 2026.8.5 (§6.8.2); the desktop
  path was not exercised.
- Verify the dev update banner clears after a signed-in reload on 9011 (§7.4).
- Run folder E2E on Linux; macOS cannot validate the Linux-only endpoints (§6.1).
- Validate browser IndexedDB cap/cross-tab eviction and an old-lineage browser replica
  reconnecting with unsent edits after sidecar rebuilding (§7.2–§7.3).
- Complete physical-phone Gantt/touch validation and performance acceptance, including
  WebKitGTK. Investigate current `web/perf/breaches.json` entries and Linux Chromium
  crashes; mobile quick-switcher measurement is missing. Mobile startup profiles in
  `local/debug/mobile-coldstart-*.cpuprofile` implicate catalog/search storage and validation.
- Full `make e2e` remains user-run; obtain a clean result after fixes. Latest full
  `make check` was user-confirmed passing on macOS on 2026-11-14. New full checks and
  local coverage measurement are deferred until explicitly requested; fresh CI is unconfirmed.

## Implementation gaps and decisions

- Finish browser recovered-note handling (§7.6.7); desktop recovery does not prove it.
  Resolve unavailable backlinks/history/graph for desktop recovered notes.
- Finish editor hotkey remapping (§8.4); workspace remapping does not cover editor keys.
- Follow up on per-edit zone rebuilding under the index lock and inline blocking mutex
  acquisition in async handlers (§14.2).
- Decide recovery policy for truncated/checksum-invalid/wrong-header CRDT sidecars
  (§7.3): rebuilding may discard accepted edits not yet flushed to Markdown.
- Reconcile M19's unchecked 30-day/1 GB release sweep and S10 with A46's explicit pins
  (§7.6.10). Confirm intent before removing the old requirement.
- Decide whether emoji “overwrite” includes artwork replacement; current behavior only
  edits the shortcode suggestion and refuses duplicates (§11.2, A34).
- Decide whether public shares should pre-render Mermaid (§13.2, §17), and whether to
  add custom emoji artwork to public shares/CLI HTML (§11.3). Any anonymous artwork
  integration needs its own authorization; authenticated image URLs cannot be reused.
- Resolve the RSS versus physical-footprint budget question (§21.11).
