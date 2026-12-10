# 0005: 3DS saves go straight to Dropbox, with no bridge

**Decided:** 2026-12-05, my ruling on #341 ("direct to Dropbox"). It extends #300 and replaces the paired-bridge proposal (#321, `docs/3ds.md`, #319) for the route between a real 3DS and Azahar on Android.

## What was decided

- **The 3DS homebrew app talks to Dropbox itself.** No bridge, hub or computer sits between the console and the relay's Dropbox backend. Azahar's side is an Android app on the save-relay Android library (#49, #254). Both push and pull through the same app folder.
- **One credential on the console:** a Dropbox refresh token scoped to the save-relay app folder, kept only on the console's SD card. It can be revoked from Dropbox and from the app. No other service's credentials ever reach the console.
- **Sign-in without a browser on the console.** The console shows a short code or a QR code, and I finish Dropbox OAuth (PKCE) on a phone. The console then holds the refresh token.
- **TLS proof before any save code.** The first build only shows that the console's TLS stack (libctru's HTTPC, or a TLS library bundled with the app) reaches Dropbox's API with certificate and hostname checks on. There is no plaintext route and no fallback that turns verification off. If the console cannot do it, the work stops and comes back to me before any fallback to the bridge (#319).
- **The relay's layout, unchanged.** One folder per title ID, and each save carries its device, timestamp and content hash, as every other save-relay game does.
- **#300's conflict rule.** When both copies changed, the newer one by timestamp wins. The other is kept as a timestamped backup that the app shows, so nothing is overwritten silently. An interrupted transfer never leaves a partial save on either side.
- **Scope.** Azahar on Android is the only emulator. Saves move only when I press push or pull on the console; the console never syncs in the background. No game files, keys or seeds are shipped or committed.

## Why

- A bridge needs a trusted computer that is on and reachable whenever the console syncs. Moving a save between a 3DS and a tablet should not need a computer in the loop.
- The bridge needs its own pairing and console identity (`docs/3ds.md`): a whole protocol to build and secure. Dropbox already has OAuth, app-folder scoping and revocation, and the relay already speaks it.
- The risk of a token on the SD card is bounded. It opens only the save-relay app folder, never the rest of the Dropbox account, and I can revoke it from Dropbox or from the app.
- Prior art shows that a console can reach Dropbox: 3DSync uploads Checkpoint backups to Dropbox from a 3DS. That is a reason to try, not proof that our TLS bar holds.

## Ruled out

- **The paired bridge (#319, `docs/3ds.md`) for this route.** It stays the fallback if the TLS proof fails, and only on my word.
- **Weaker TLS to make the console work:** plain HTTP, verification turned off, or a pinned key in place of hostname checks against Dropbox. A failed proof means stop and report.
- **Other services' credentials on the console** (Nextcloud, Google Drive). #341 rules them out.
- **Background sync on the console.** Out of scope for #341.

## Risk

- **The console's TLS stack is unverified.** Whether HTTPC or a bundled library can negotiate a cipher suite Dropbox accepts, with certificate and hostname checks on, is the first gate. If it fails, this ADR is reopened, not worked around.
- **Clock trust.** Newest-wins depends on the console's clock. As `docs/3ds.md` already requires, an equal or untrustworthy timestamp asks me rather than picking a winner.
- **Layout mapping is unverified.** Azahar keeps a title's save as plain files under `sdmc/Nintendo 3DS/<32 zeros>/<32 zeros>/title/00040000/<title id low>/data/00000001/`. Checkpoint backups are also plain files, one folder per backup. Whether they match file for file must be shown on one title, with the save loading in Azahar, before the apps rely on it.
- **A lost SD card exposes the token.** Revoking from Dropbox ends it. The app's sign-out must delete the token and revoke it.

## Addendum (2026-12-09): No-browser sign-in core (#619)

- `3ds/src/signin.rs` builds the console's no-browser sign-in on save-relay's existing Dropbox no-redirect PKCE (`S256`) code flow (`src/oauth.rs`: `DROPBOX`, `authorize_url` with empty `redirect_uri`, `finish_code`), asking only for the App folder scope with `token_access_type=offline` and no client secret.
- No URL shortener sits in the sign-in flow (`short_link` returns the Dropbox URL directly), and `qr_payload` returns the exact URL bytes for the future screen layer without adding a QR dependency here.
- `TokenStore` writes only the refresh token to a caller-chosen path via a sibling temp file (write, flush/sync, rename) with framing so a half-written temp or target file is never read back (`0600` on Unix hosts; FAT32 SD cards on the console have no Unix mode bits, so App folder scope and revocation remain the boundary).
- Live Dropbox acceptance of the no-redirect code flow with the registered app key has not been verified against Dropbox's servers or on a real console yet; if live verification finds that Dropbox rejects no-redirect for this registration, this ADR will be revisited rather than guessing.
