// The panel's views: plain components over props, so they run the same in the browser panel
// and in Game Mode. They hold no state of their own; App.tsx loads data and routes. Every
// control is a <button data-focus="id"> (controller focus, see focus.ts); none hides on hover.

import QRCode from "qrcode";
import { useState, type ReactNode } from "react";
import type {
  Answer,
  Card,
  Held,
  HistoryData,
  MirrorStatus,
  PendingChoice,
  SetupData,
  Side,
  SignInPrompt,
  SteamGame,
} from "./api.ts";
import { Control } from "./control.tsx";
import { useFocusScope } from "./focus.ts";
import { playtime, when } from "./format.ts";
import { MirrorRow } from "./MirrorRow.tsx";
import { SLOTS, type Slot } from "./slot.ts";

/** A view's root: the heading, the focus scope (arrows, Escape) and the focus ring's home. */
export function Screen(props: {
  title: string;
  onBack: (() => void) | null;
  initial?: string;
  ariaLabel?: string;
  inertBackground?: boolean;
  children: ReactNode;
}) {
  const { ref, onKeyDown } = useFocusScope(props.onBack, props.initial);
  return (
    <section className="screen" ref={ref} onKeyDown={onKeyDown} aria-label={props.ariaLabel ?? props.title}>
      <header {...(props.inertBackground ? { inert: "" } : {})}>
        {props.onBack && (
          <Control
            data-focus={props.inertBackground ? undefined : "back"}
            tabIndex={props.inertBackground ? -1 : undefined}
            className="btn"
            onClick={props.onBack}
          >
            <svg className="icon" viewBox="0 0 24 24" aria-hidden="true" focusable="false"><path d="M20 12 H5" /><path d="M11 6 L5 12 L11 18" /></svg>Back
          </Control>
        )}
        <h1>{props.title}</h1>
      </header>
      {props.children}
    </section>
  );
}

export type BannerTone = "info" | "warning" | "danger" | "success";

const bannerIcons: Record<BannerTone, ReactNode> = {
  info: <><circle cx="12" cy="12" r="9.5" /><path d="M12 11 V17" /><path d="M12 7.2 V7.3" /></>,
  warning: <><path d="M12 3 L22 20 H2 Z" /><path d="M12 10 V14" /><path d="M12 17.2 V17.3" /></>,
  danger: <><circle cx="12" cy="12" r="9.5" /><path d="m9 9 6 6m0-6-6 6" /></>,
  success: <><circle cx="12" cy="12" r="9.5" /><path d="m7.5 12.5 3 3 6-7" /></>,
};

export function Banner(props: { tone: BannerTone; children: ReactNode; title?: string; role?: "status" | "alert" }) {
  return (
    <div className={`banner banner-${props.tone}`} role={props.role ?? "status"}>
      <svg className="banner-icon" viewBox="0 0 24 24" aria-hidden="true" focusable="false">
        {bannerIcons[props.tone]}
      </svg>
      <div>
        {props.title && <p className="banner-title">{props.title}</p>}
        <p className="banner-text">{props.children}</p>
      </div>
    </div>
  );
}

export function ErrorBanner(props: { message: string | null }) {
  if (!props.message) return null;
  return <Banner tone="danger" role="alert">{props.message}</Banner>;
}

export function LoadingView(props: { title: string; error: string | null; onBack: () => void }) {
  return (
    <Screen title={props.title} onBack={props.onBack}>
      <ErrorBanner message={props.error} />
      {!props.error && <p className="meta">Loading…</p>}
    </Screen>
  );
}

export interface GameRow {
  game: string;
  held: Held | null;
  server: Side | null;
  pending: PendingChoice | null;
}

export function GamesView(props: {
  games: GameRow[];
  error: string | null;
  initial?: string;
  onOpen: (game: string) => void;
  onPending: () => void;
  onSignIn: () => void;
  onAddGames?: () => void;
  /** The `mirror-status` row (X9); `null` or absent hides it. */
  mirror?: MirrorStatus | null;
  mirrorBusy?: boolean;
  onSync?: () => void;
}) {
  const waiting = props.games.filter((g) => g.pending).length;
  return (
    <Screen title="Games" onBack={null} initial={props.initial}>
      <ErrorBanner message={props.error} />
      <MirrorRow status={props.mirror ?? null} busy={props.mirrorBusy ?? false} onSync={props.onSync ?? (() => undefined)} />
      <ul className="list">
        {props.games.map((g) => (
          <li key={g.game}>
            <Control
              data-focus={`game:${g.game}`}
              className="btn row"
              onClick={() => props.onOpen(g.game)}
            >
              <span className="name label">{g.game}</span>
              <span className="meta">
                {g.held ? `Open on ${g.held.device} since ${when(g.held.since)}` : "Not open"}
                {g.server ? ` · saved by ${g.server.device}` : " · nothing saved yet"}
              </span>
              {g.pending && <span className="badge badge-warning">Choice waiting</span>}
            </Control>
          </li>
        ))}
        {props.games.length === 0 && !props.error && <li className="meta">No games yet.</li>}
      </ul>
      <footer>
        <Control data-focus="pending" className="btn" onClick={props.onPending}>
          Pending choices ({waiting})
        </Control>
        <Control data-focus="signin" className="btn" onClick={props.onSignIn}>
          Sign in…
        </Control>
        {props.onAddGames && (
          <Control data-focus="add-games" className="btn" onClick={props.onAddGames}>
            Add games…
          </Control>
        )}
      </footer>
    </Screen>
  );
}

export function AddGamesView(props: {
  games: SteamGame[] | null;
  added: Readonly<Record<number, boolean>>;
  loading: boolean;
  busy: boolean;
  busyAppId: number | null;
  error: string | null;
  notice: string | null;
  initial?: string;
  onRefresh: () => void;
  onAdd: (appId: number) => void;
  onRemove: (appId: number) => void;
  onAddMany: (appIds: number[]) => void;
  onBack: () => void;
}) {
  const [confirmIds, setConfirmIds] = useState<number[] | null>(null);
  const games = [...(props.games ?? [])].sort((a, b) => {
    const rank = (cloud: SteamGame["steam_cloud"]) => cloud === "no" ? 0 : cloud === "unknown" ? 1 : 2;
    return rank(a.steam_cloud) - rank(b.steam_cloud) || a.name.localeCompare(b.name) || a.app_id - b.app_id;
  });
  const added = (game: SteamGame) => props.added[game.app_id] ?? game.wrapped;
  const eligible = games.filter((game) => game.steam_cloud === "no" && game.saves !== "none" && !added(game));
  const confirming = confirmIds !== null;
  return (
    <Screen
      title="Add games"
      onBack={confirming ? () => setConfirmIds(null) : props.onBack}
      initial={confirming ? "bulk-cancel" : (props.initial ?? "back")}
      ariaLabel={confirming ? "Add all games without Steam Cloud?" : undefined}
      inertBackground={confirming}
    >
      <ErrorBanner message={props.error} />
      {props.notice && <Banner tone="success">{props.notice}</Banner>}
      {props.loading && (
        <p className="meta">Checking Steam Store and save data for your games. The first time can take a minute or two.</p>
      )}
      {props.games && (
        <>
          <ul className="list" {...(confirming ? { inert: "" } : {})}>
            <li>
              <Control
                data-focus={confirming ? undefined : "add-all"}
                tabIndex={confirming ? -1 : undefined}
                className="btn btn-primary"
                disabled={props.busy || eligible.length === 0}
                onClick={() => setConfirmIds(eligible.map((game) => game.app_id))}
              >
                Add all without Steam Cloud ({eligible.length})
              </Control>
            </li>
            {games.map((game) => {
              const isAdded = added(game);
              const canAdd = game.saves !== "none";
              return (
                <li key={game.app_id}>
                  <Control
                    data-focus={confirming ? undefined : `steam-game:${game.app_id}`}
                    tabIndex={confirming ? -1 : undefined}
                    className="btn row steam-game-row"
                    disabled={props.busy || (!isAdded && !canAdd)}
                    onClick={() => isAdded ? props.onRemove(game.app_id) : props.onAdd(game.app_id)}
                  >
                    <span className="name label" style={{ minWidth: 0 }}>{game.name}</span>
                    <span className="meta">
                      {game.steam_cloud === "no" ? "No Steam Cloud" : game.steam_cloud === "yes" ? "Steam Cloud" : "Unknown"}
                      {game.saves === "none" ? " · Saves folder not known" : " · Saves folder known"}
                    </span>
                    {isAdded ? <>
                      <span className="badge badge-success">Added</span>
                      <span className="btn">Remove</span>
                    </> : canAdd ? (
                      <span className="btn btn-primary">{props.busyAppId === game.app_id ? "Working…" : "Add"}</span>
                    ) : (
                      <span>Unavailable</span>
                    )}
                  </Control>
                </li>
              );
            })}
            {games.length === 0 && !props.loading && <li className="meta">No installed games found.</li>}
          </ul>
          <footer {...(confirming ? { inert: "" } : {})}>
            <Control
              data-focus={confirming ? undefined : "refresh-games"}
              tabIndex={confirming ? -1 : undefined}
              className="btn"
              disabled={props.busy || props.loading}
              onClick={props.onRefresh}
            >
              Refresh list
            </Control>
          </footer>
        </>
      )}
      {confirming && (
        <div className="scrim">
          <div className="dialog" role="dialog" aria-modal="true" aria-label="Add all games without Steam Cloud?">
            <h2>Add {confirmIds.length} {confirmIds.length === 1 ? "game" : "games"}?</h2>
            <p>
              {confirmIds.length === 1
                ? "This game has no Steam Cloud and a known saves folder."
                : `These ${confirmIds.length} games have no Steam Cloud and known saves folders.`}
            </p>
            <div className="dialog-actions">
              <Control data-focus="bulk-cancel" className="btn" onClick={() => setConfirmIds(null)}>Cancel</Control>
              <Control
                data-focus="bulk-confirm"
                className="btn btn-primary"
                disabled={props.busy}
                onClick={() => {
                  const selected = confirmIds;
                  setConfirmIds(null);
                  if (selected.length) props.onAddMany(selected);
                }}
              >Add {confirmIds.length}</Control>
            </div>
          </div>
        </div>
      )}
    </Screen>
  );
}

export function ChoiceCard(props: {
  focus: "keep-server" | "keep-local";
  eyebrow: string;
  action: string;
  side: Side | null;
  card: Card | null;
  disabled?: boolean;
  onPick: () => void;
}) {
  const { side, card } = props;
  const time = playtime(card?.playtime_secs ?? null);
  return (
    <Control
      type="button"
      data-focus={props.focus}
      className="choice-card ds-choice-card"
      disabled={props.disabled}
      onClick={props.onPick}
    >
      <p className="choice-eyebrow ds-choice-eyebrow">{props.eyebrow}</p>
      <p className="choice-place ds-choice-place">{card?.place ?? "No place recorded"}</p>
      {side ? (
        <p className="choice-facts ds-choice-facts">
          {side.device} · {when(side.time)}
        </p>
      ) : (
        <p className="choice-facts ds-choice-facts">No saves.</p>
      )}
      {time && <p className="choice-facts ds-choice-facts">Played {time}</p>}
      {side?.revision !== null && side?.revision !== undefined && (
        <p className="choice-facts ds-choice-facts">Revision {side.revision}</p>
      )}
      <span className="choice-action ds-choice-action">
        <span className="btn btn-primary ds-btn ds-btn-primary">{props.action}</span>
      </span>
    </Control>
  );
}

export function CardView(props: { title: string; side: Side | null; card: Card | null }) {
  const { side, card } = props;
  const time = playtime(card?.playtime_secs ?? null);
  return (
    <div className="card">
      <h2>{props.title}</h2>
      {side ? (
        <>
          <p className="big">{card?.place ?? "No place recorded"}</p>
          <p>
            {side.device} · {when(side.time)}
          </p>
          {time && <p>Played {time}</p>}
          {side.revision !== null && <p className="meta">Revision {side.revision}</p>}
        </>
      ) : (
        <p>No saves.</p>
      )}
    </div>
  );
}

export function ConflictView(props: {
  choice: PendingChoice;
  error: string | null;
  notice: string | null;
  /** True while an answer is being sent, and after one was accepted: no other can be picked. */
  busy?: boolean;
  onAnswer: (answer: Answer) => void;
  onBack: () => void;
}) {
  const { choice } = props;
  return (
    <Screen title={`${choice.game}: two versions`} onBack={props.onBack}>
      <ErrorBanner message={props.error} />
      {props.notice && <Banner tone="success">{props.notice}</Banner>}
      <Banner tone="info">Both this machine and the server changed. Nothing is overwritten until you choose.</Banner>
      <div className="cards choice ds-choice" role="group">
        <ChoiceCard
          focus="keep-server"
          eyebrow="On the server"
          action="Keep server"
          side={choice.server}
          card={choice.server_card}
          disabled={props.busy}
          onPick={() => props.onAnswer("keep_server")}
        />
        <ChoiceCard
          focus="keep-local"
          eyebrow="On this machine"
          action="Keep local"
          side={choice.local}
          card={choice.local_card}
          disabled={props.busy}
          onPick={() => props.onAnswer("keep_local")}
        />
      </div>
    </Screen>
  );
}

export function HeldView(props: {
  game: string;
  held: Held;
  error: string | null;
  notice: string | null;
  /** True while an answer is being sent, and after one was accepted: no other can be picked. */
  busy?: boolean;
  onAnswer: (answer: Answer) => void;
  onBack: () => void;
}) {
  return (
    <Screen title={`${props.game} is open elsewhere`} onBack={props.onBack} initial="wait">
      <ErrorBanner message={props.error} />
      {props.notice && <Banner tone="success">{props.notice}</Banner>}
      <Banner tone="warning" title={`Open on ${props.held.device} since ${when(props.held.since)}`}>
        Playing anyway can lose the other machine's newest saves.
      </Banner>
      <footer>
        <Control data-focus="wait" className="btn btn-primary" disabled={props.busy} onClick={() => props.onAnswer("wait")}>
          Wait
        </Control>
        <Control data-focus="anyway" className="btn btn-danger" disabled={props.busy} onClick={() => props.onAnswer("play_anyway")}>
          Play anyway
        </Control>
      </footer>
    </Screen>
  );
}

export function PendingView(props: {
  choices: PendingChoice[];
  onOpen: (choice: PendingChoice) => void;
  onBack: () => void;
}) {
  return (
    <Screen title="Pending choices" onBack={props.onBack}>
      <ul className="list">
        {props.choices.map((c) => (
          <li key={c.game}>
            <Control
              data-focus={`choice:${c.game}`}
              className="btn row"
              onClick={() => props.onOpen(c)}
            >
              <span className="name label">{c.game}</span>
              <span className="meta">
                {c.kind === "conflict"
                  ? "Both sides changed"
                  : `Open on ${c.held?.device ?? "another machine"}`}
                {" · "}
                {when(c.time)}
              </span>
            </Control>
          </li>
        ))}
        {props.choices.length === 0 && <li className="meta">Nothing is waiting for you.</li>}
      </ul>
    </Screen>
  );
}

export function SlotPicker(props: {
  slot: Slot | null;
  onChange: (slot: Slot | null) => void;
  disabled?: boolean;
}) {
  const button = (target: Slot | null, label: string, focus: string) => (
    <Control
      key={focus}
      type="button"
      data-focus={props.disabled ? undefined : focus}
      tabIndex={props.disabled ? -1 : undefined}
      className={props.slot === target ? "btn btn-primary" : "btn"}
      aria-pressed={props.slot === target}
      disabled={props.disabled}
      onClick={() => props.onChange(target)}
    >
      {label}
    </Control>
  );
  return (
    <div
      className="slot-picker"
      role="group"
      aria-label="Save slot"
      style={{ display: "flex", flexWrap: "wrap", gap: "var(--space-4)" }}
    >
      <p className="meta" style={{ flexBasis: "100%", margin: 0 }}>Save slot</p>
      {button(null, "Default", "slot:default")}
      {SLOTS.map((slot) => button(slot, String(slot), `slot:${slot}`))}
    </div>
  );
}

export function TimelineView(props: {
  history: HistoryData;
  pictureUrl: (game: string, entry: string, file: string) => string | null;
  /** The entry waiting for its confirm, if any. */
  confirm: string | null;
  error: string | null;
  notice: string | null;
  restoring?: boolean;
  initial?: string;
  slot?: Slot | null;
  onSlotChange?: (slot: Slot | null) => void;
  onAsk: (entry: string) => void;
  onConfirm: () => void;
  onCancel: () => void;
  onBack: () => void;
}) {
  const { history, confirm } = props;
  const entry = confirm ? history.entries.find((e) => e.entry === confirm) : null;
  return (
    <Screen
      title={`${history.game}: history`}
      ariaLabel={confirm ? "Restore these saves?" : undefined}
      onBack={confirm ? props.onCancel : props.onBack}
      initial={confirm ? "cancel" : (props.initial ?? "back")}
      inertBackground={Boolean(confirm)}
    >
      <ErrorBanner message={props.error} />
      {props.notice && <Banner tone="success">{props.notice}</Banner>}
      <ul className="list" {...(confirm ? { inert: "" } : {})}>
        {history.entries.map((e) => {
          const src = e.card?.picture ? props.pictureUrl(history.game, e.entry, e.card.picture) : null;
          const time = playtime(e.card?.playtime_secs ?? null);
          return (
            <li key={e.entry}>
              <div className="save">
                <span className="picture">
                  {src ? (
                    <img src={src} alt="" />
                  ) : (
                    <svg className="icon" viewBox="0 0 24 24" aria-hidden="true" focusable="false">
                      <rect x="3" y="4" width="18" height="16" rx="2" />
                      <path d="M3 17 L9 11 L13 15 L16 12 L21 17" />
                    </svg>
                  )}
                </span>
                <span className="save-body">
                  <p className="save-place body-lg">{e.card?.place ?? "No place recorded"}</p>
                  <p className="save-facts meta">
                    {e.device} · {when(e.time)}
                    {time ? ` · played ${time}` : ""}
                  </p>
                </span>
                <span className="save-side">
                  {e.current ? (
                    <span className="badge">
                      <svg className="icon" viewBox="0 0 24 24" aria-hidden="true" focusable="false">
                        <circle cx="12" cy="12" r="9.5" />
                        <path d="M7.5 12.5 L10.5 15.5 L16.5 9" />
                      </svg>
                      Current
                    </span>
                  ) : (
                    <Control
                      data-focus={confirm ? undefined : `restore:${e.entry}`}
                      tabIndex={confirm ? -1 : undefined}
                      className="btn"
                      disabled={props.restoring}
                      onClick={() => props.onAsk(e.entry)}
                    >
                      Restore
                    </Control>
                  )}
                </span>
              </div>
            </li>
          );
        })}
      </ul>
      {props.onSlotChange && (
        <div {...(confirm ? { inert: "" } : {})}>
          <SlotPicker
            slot={props.slot ?? null}
            onChange={props.onSlotChange}
            disabled={Boolean(confirm)}
          />
        </div>
      )}
      {confirm && (
        <div className="scrim">
          <div className="dialog" role="dialog" aria-modal="true" aria-label="Restore these saves?">
            <h2>Restore these saves?</h2>
            <p className="dialog-entry" style={{ fontWeight: 700 }}>
              {entry?.card?.place ?? "No place recorded"} · {entry ? when(entry.time) : ""}
            </p>
            <p className="muted">
              Your saves on the server become a copy of this entry. Unsynced changes on this machine
              are kept as a backup first.
            </p>
            <div className="dialog-actions">
              <Control data-focus="cancel" className="btn" disabled={props.restoring} onClick={props.onCancel}>
                Cancel
              </Control>
              <Control data-focus="confirm" className="btn btn-primary" disabled={props.restoring} onClick={props.onConfirm}>
                {props.restoring ? "Restoring…" : "Restore"}
              </Control>
            </div>
          </div>
        </div>
      )}
    </Screen>
  );
}

/** The QR code as an inline SVG (sync, so it renders on the server and in tests too). */
export function QrCode(props: { text: string }) {
  const qr = QRCode.create(props.text, { errorCorrectionLevel: "M" });
  const n = qr.modules.size;
  const quiet = 4;
  let d = "";
  for (let y = 0; y < n; y++) {
    for (let x = 0; x < n; x++) {
      if (qr.modules.get(x, y)) d += `M${x + quiet} ${y + quiet}h1v1h-1z`;
    }
  }
  const size = n + quiet * 2;
  return (
    <svg
      className="qr"
      role="img"
      aria-label={`QR code for ${props.text}`}
      viewBox={`0 0 ${size} ${size}`}
      shapeRendering="crispEdges"
    >
      <rect width={size} height={size} fill="#fff" />
      <path d={d} fill="#000" />
    </svg>
  );
}

export function SignInView(props: {
  prompt: SignInPrompt | null;
  error: string | null;
  /** True while `setup --finish` runs (for Google, until the code is entered on the phone). */
  finishing?: boolean;
  /** The finished setup: the service is signed in. */
  done?: SetupData | null;
  /** Finish the sign-in: Dropbox with the code its page showed, Google with none (a retry). */
  onFinish?: (code?: string) => void;
  /** The services whose sign-in is starting: they cannot be picked again until it answers. */
  picking?: readonly string[];
  onPick: (service: "gdrive" | "dropbox") => void;
  onBack: () => void;
}) {
  const { prompt } = props;
  const [code, setCode] = useState("");
  if (!prompt) {
    return (
      <Screen title="Sign in" onBack={props.onBack}>
        <ErrorBanner message={props.error} />
        <Banner tone="info">Nextcloud is set up on the command line, not here.</Banner>
        <footer>
          <Control data-focus="gdrive" className="btn" disabled={props.picking?.includes("gdrive")} onClick={() => props.onPick("gdrive")}>
            Google Drive
          </Control>
          <Control data-focus="dropbox" className="btn" disabled={props.picking?.includes("dropbox")} onClick={() => props.onPick("dropbox")}>
            Dropbox
          </Control>
        </footer>
      </Screen>
    );
  }
  const name = prompt.service === "gdrive" ? "Google Drive" : "Dropbox";
  if (props.done) {
    return (
      <Screen title={`Sign in to ${name}`} onBack={props.onBack}>
        <Banner tone="success" title="Signed in">
          Save Relay now keeps your saves in {name}
          {props.done.user ? ` (${props.done.user})` : ""}.
        </Banner>
      </Screen>
    );
  }
  const dropbox = prompt.service === "dropbox";
  const typed = code.trim();
  return (
    <Screen title={`Sign in to ${name}`} onBack={props.onBack}>
      <ErrorBanner message={props.error} />
      <div className="signin">
        <div className="qr-box">
          <QrCode text={prompt.url} />
        </div>
        <div>
          <p className="qr-label">Scan it, or open this address</p>
          <p className="address">{prompt.url}</p>
          {prompt.code && (
            <>
              <p className="qr-label">Type this code</p>
              <p className="code">{prompt.code}</p>
            </>
          )}
          {dropbox ? (
            <p className="meta">Open the page and allow Save Relay. Dropbox then shows a code: type it below.</p>
          ) : (
            <p className="meta">{prompt.message}</p>
          )}
          <p className="meta">Expires {when(prompt.expires_at)}.</p>
          {dropbox ? (
            <form
              className="signin-finish"
              onSubmit={(event) => {
                event.preventDefault();
                if (typed && !props.finishing) props.onFinish?.(typed);
              }}
            >
              <label className="qr-label" htmlFor="signin-code">Code from Dropbox</label>
              <input
                id="signin-code"
                data-focus="signin-code"
                className="field"
                type="text"
                autoComplete="off"
                autoCapitalize="off"
                spellCheck={false}
                value={code}
                disabled={props.finishing}
                onChange={(event) => setCode(event.target.value)}
              />
              <button data-focus="finish" type="submit" className="btn btn-primary" disabled={props.finishing || !typed}>
                {props.finishing ? "Finishing…" : "Finish"}
              </button>
            </form>
          ) : props.finishing ? (
            <p className="meta" role="status">Waiting for you to finish on your phone…</p>
          ) : props.error && props.onFinish ? (
            <button data-focus="finish" className="btn" onClick={() => props.onFinish?.()}>
              Check again
            </button>
          ) : null}
        </div>
      </div>
    </Screen>
  );
}
