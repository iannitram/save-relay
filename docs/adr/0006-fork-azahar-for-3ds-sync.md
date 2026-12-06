# 0006: Fork Azahar for 3DS save sync

**Decided:** 2026-12-05, in the grilling session with the Project Manager. My rulings behind it: "Make it part of 1.0" (3DS in 1.0), "Azahar on Android only", "Fork Azahar 1.0", "Wi-Fi app only" (the console), and the service rule: all three services through phone and computer, Dropbox only on the console.

## Context

M21 needs a 3DS save made on my New 3DS XL to load in Azahar on my Galaxy Tab S12+, and back. Azahar (the merger of the Citra forks and Lime3DS) is a fast-moving GPL-3.0 project with frequent releases. On Android its user folder sits behind the Storage Access Framework, so an outside app needs a folder grant and cannot tell when a title starts or stops.

## What was decided

- **Our own fork, `iannitram/Azahar-Universal` (GPL-3.0), with save-relay built in,** is the 1.0 route for Azahar on Android (#396). The fork pulls a title's save before it starts and pushes after it stops, through the Android library (#375) on whichever of Dropbox, Google Drive or Nextcloud I chose.
- **save-relay stays MIT.** The fork links the save-relay Android release asset; the GPL-3.0 code lives only in the fork. Nothing from Azahar is copied into this repo.
- **The console side is the Wi-Fi homebrew app straight to Dropbox** (#341, ADR 0005). No SD-card route. The paired bridge (#319) is only a fallback.
- **Conflicts:** newest wins, and the older copy is kept as a restorable backup (Q9, confirmed 2026-12-05).
- Desktop Azahar (#397), other forks (#395) and Nextcloud or Drive on the console (#398) are after 1.0.

## Why

- Inside the emulator, sync can run at the exact moment a title starts and stops, with no second app, no folder grant and no "is Azahar running" guess.
- I chose a fork over a separate app for 1.0.

## Ruled out

- **A separate Android app** that reads Azahar's folder through a Storage Access Framework grant: a second app to install, and it cannot see when a title is running. It may come back as the save manager app (#403) after 1.0.
- **Desktop Azahar and other forks in 1.0:** after 1.0.

## Consequences

- **Ongoing upstream syncs:** the fork must follow Azahar's releases. Sync pull requests merge the real upstream commit (not cherry-picks), and each sync re-checks that the save-relay hooks still fire at title start and stop.
- The fork's license is GPL-3.0; its repo carries Azahar's licence and notices. save-relay's own code and docs stay MIT.
- A save-layout change upstream breaks the mapping in `threeds::layout` (#393); the fork's sync checks catch it with synthetic fixtures (#394). No game data, keys or dumps go into either repo.
