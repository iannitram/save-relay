Stage: Dev Loop
Since: 2026-10-31
Kind: own
Spec: SPEC.md   Roadmap: ROADMAP.md   Code map: docs/code-map.md
Platforms: linux, windows (unsigned by owner decision for 1.0, Q6), mac (Apple Silicon CLI only, SPEC M17 as narrowed 2026-11-25), ios (M18) and android (M20, a Must by owner ruling 2026-11-25, Q2). The SPEC changes of 2026-11-25 were approved by the owner the same day.
Peers reviewed: 2026-10-31   (the list is in SPEC.md, Prior art)
Notes: Audited 2026-12-07 at main `eee82c1` (#424 merged). Stage stays Dev Loop: rc.3 is the newest release (2026-11-26); about 30 PRs merged since, none released or device-verified: installer contract version 2 (#371), the Dropbox upload session (#349), release gates (#374), the Android `.aar` (#375), the compatibility rule (#377), the panel token fix (K9, #378), bounded reads (K5, #419), token rotation (K8, #418) and the C interface for M18 (#373). 3DS is in 1.0 (M21); iOS is after 1.0 (my ruling 2026-12-05). My ruling 2026-12-07: Save Relay is the save sync and install backend, Hangar the install frontend, Universal-libs everything else; the ACNH home-network hub moves here and is part of 1.0 (my ruling 2026-12-07: "Make it part of 1.0"; #433 and its children); ACNH's working code is ported, not rewritten (my ruling 2026-12-07; ROADMAP.md run order N); the 3DS bridge #319 drops out of 1.0 if the console TLS test in #341 passes. Open agent work: K4 #436, K6 #437, K7 #438; #379 (PR #432); #376 (PR #431); publisher #384, #385, #386; update path #353; docs #381, #429, #434; 3DS #393 (PR #423), #394 (PR #428), #396, #425, #430; flaky test #435; then rc.4 (#387) and the release checklist (#392). Acceptance gates (my devices): Mac #287, #238, #390; Android #388, #389; providers #47; installer G6 #391; handheld #212, #72, #73; 3DS #399; final #26. Order and evidence: ROADMAP.md; source ownership: docs/code-map.md.

Stages: Proposal -> Spec -> Roadmap -> Dev Loop -> Prototype / Beta.
What each stage means and who moves a project: `PIPELINE.md` in the pipeline repo (private).
The Project Manager updates this file when the stage changes and adds a CHANGELOG line.
