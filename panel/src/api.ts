// The `--json` envelope and the `data` types the panel reads, mirroring src/api.rs (see
// docs/code-map.md, "API shape"). Field names are the JSON names; never rename one here
// without the Rust side.

export type Action =
  | "noop"
  | "adopted"
  | "pulled"
  | "pushed"
  | "offline"
  | "deferred"
  | "conflict"
  | "held";

export type Decision = "noop" | "adopt" | "pull" | "push" | "conflict" | "offline" | "held";

export interface Side {
  device: string;
  time: string;
  revision: number | null;
}

export interface Held {
  device: string;
  since: string;
}

export interface Card {
  format: number;
  device: string;
  time: string;
  playtime_secs: number | null;
  place: string | null;
  picture: string | null;
}

export interface Counts {
  uploaded: number;
  downloaded: number;
  deleted: number;
}

/** `data` of `pull` and `push` (Rust `SyncReport`: `SyncData` flattened plus three fields). */
export interface SyncReport {
  game: string;
  action: Action;
  revision: number | null;
  server: Side | null;
  local: Side | null;
  backup: string | null;
  counts: Counts;
  message: string;
  held: Held | null;
  server_card: Card | null;
  local_card: Card | null;
  /** The folder holding the local files this pull replaced (K6); `null` when none were. */
  safety_copy: string | null;
}

export type ChoiceKind = "conflict" | "held";

/** JSON form; the command line takes kebab case (`keep-server`). */
export type Answer = "keep_server" | "keep_local" | "play_anyway" | "wait";

export interface PendingChoice {
  format: number;
  game: string;
  kind: ChoiceKind;
  server: Side | null;
  local: Side | null;
  server_card: Card | null;
  local_card: Card | null;
  held: Held | null;
  time: string;
  answer: Answer | null;
}

export interface StatusData {
  game: string;
  service: string;
  reachable: boolean;
  would: Decision;
  server: Side | null;
  local: Side | null;
  last_synced_revision: number | null;
  local_changed: boolean;
  message: string;
  held: Held | null;
  pending: PendingChoice | null;
  /** A push on this machine has not yet left the saves in step (#365). */
  push_waiting?: boolean;
  /** A checkpoint could not write this machine's open-elsewhere mark back (#490). */
  mark_waiting?: boolean;
}

/** One game's verdict in `mirror status` (X9): the game id and the two clouds' compare verdict. */
export interface MirrorGame {
  game: string;
  verdict: string;
}

/** `data` of `mirror-status` (X9): the two clouds' service keys, each game's verdict, and the
 * games whose second cloud is behind. */
export interface MirrorStatus {
  primary: string;
  secondary: string;
  games: MirrorGame[];
  pending: string[];
}

export interface HistoryEntry {
  entry: string;
  device: string;
  time: string;
  current: boolean;
  card: Card | null;
}

export interface HistoryData {
  game: string;
  current: string | null;
  entries: HistoryEntry[];
}

export interface WhereGame {
  game: string;
  held: Held | null;
  server: Side | null;
  /** This machine's safety copies of the files pulls replaced (K6), newest first. */
  safety_copies: string[];
}

export interface WhereData {
  games: WhereGame[];
}

export interface RestoreData {
  game: string;
  entry: string;
  revision: number;
  new_entry: string;
  backup: string | null;
  counts: Counts;
  message: string;
  /** The folder holding the local files this restore replaced, as they were (K6); null when
   * nothing was replaced. */
  safety_copy: string | null;
}

/** `data` of `setup` (src/api.rs `SetupData`): never the password or a token. */
export interface SetupData {
  service: string;
  server: string;
  /** For Google Drive and Dropbox, the account's e-mail address. */
  user: string;
  device: string;
  root: string;
  credential_store: string;
}

/** `data` of `setup --no-browser`: show `url` as a QR code and `code` as text. */
export interface SignInPrompt {
  service: string;
  url: string;
  code: string | null;
  expires_at: string;
  message: string;
}

export type WhichSource = "manifest" | "ludusavi";

export interface WhichData {
  app_id: number;
  game: string;
  name: string;
  saves_dir: string;
  include: string[];
  source: WhichSource;
  message: string;
}

export type SteamCloud = "yes" | "no" | "unknown";
export type SteamSaves = "manifest" | "ludusavi" | "none";

export interface SteamGame {
  app_id: number;
  name: string;
  steam_cloud: SteamCloud;
  saves: SteamSaves;
  wrapped: boolean;
}

export interface SteamGamesData {
  games: SteamGame[];
  unknown: number;
}

export interface InstallWrapApp {
  app_id: number;
  user_id: string;
  before: string | null;
  after: string | null;
}

export type InstallWrapSkipReason = "steam_cloud_unknown" | "no_saves_entry";

export interface InstallWrapSkipped {
  app_id: number;
  name: string;
  reason: InstallWrapSkipReason;
}

export interface InstallWrapData {
  dry_run: boolean;
  changed: InstallWrapApp[];
  skipped: InstallWrapSkipped[];
  backups: string[];
  message: string;
}

export interface LaunchOptionData {
  app_id: number;
  before: string | null;
  after: string | null;
}

export interface AnswerData {
  game: string;
  kind: ChoiceKind;
  answer: Answer;
  message: string;
}

export interface PictureData {
  path: string;
  bytes: number;
}

export interface ErrorBody {
  code: string;
  message: string;
}

/** One `--json` line: `{"ok":true,"command":..,"data":..}` or `{"ok":false,..,"error":..}`. */
export type Envelope<T> =
  | { ok: true; command: string; data: T }
  | { ok: false; command: string; error: ErrorBody };
