// The panel: loads data over the Bridge and routes between the views (views.tsx). The Decky
// plugin renders this same component inside Game Mode.

import { useCallback, useEffect, useRef, useState, type Dispatch, type SetStateAction } from "react";
import type {
  Answer,
  HistoryData,
  InstallWrapData,
  LaunchOptionData,
  MirrorStatus,
  PendingChoice,
  SetupData,
  SignInPrompt,
  StatusData,
  SteamGamesData,
  WhereData,
} from "./api.ts";
import { call, choose, finishSignIn, PanelError, restore, signIn } from "./actions.ts";
import type { Bridge } from "./bridge.ts";
import { slotArgs, type Slot } from "./slot.ts";
import {
  ConflictView,
  AddGamesView,
  GamesView,
  HeldView,
  LoadingView,
  PendingView,
  SignInView,
  TimelineView,
  type GameRow,
} from "./views.tsx";

export interface AppProps {
  bridge: Bridge;
  /** Where an entry's picture is served; the default is the panel server's, with the token. */
  pictureUrl?: (game: string, entry: string, file: string) => string | null;
  /** The panel's injected token, which the default picture URL carries. */
  token?: string | null;
}

type Route =
  | { view: "games"; initial?: string }
  | { view: "add-games" }
  | { view: "pending" }
  | { view: "timeline"; game: string }
  | { view: "choice"; choice: PendingChoice; from: "games" | "pending" }
  | { view: "signin" };

const message = (e: unknown) => (e instanceof Error ? e.message : String(e));

export function App({ bridge, pictureUrl, token }: AppProps) {
  const [route, setRoute] = useState<Route>({ view: "games" });
  const [rows, setRows] = useState<GameRow[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [addedOverrides, setAddedOverrides] = useState<Record<number, boolean>>({});
  const [mirror, setMirror] = useState<MirrorStatus | null>(null);
  const [mirrorBusy, setMirrorBusy] = useState(false);
  const [slot, setSlot] = useState<Slot | null>(null);
  const [answering, setAnswering] = useState(false);
  const answerInFlight = useRef(false);
  // The game whose choice took an answer in the view now shown. A waiting launch reads that answer
  // up to a second later, so another press here would replace it (#896).
  const [answered, setAnswered] = useState<string | null>(null);

  // The last rows shown: a `status` that fails keeps that game's pending choice from them.
  const shown = useRef<GameRow[]>([]);

  const load = useCallback(async () => {
    try {
      const { games } = await call<WhereData>(bridge, "where", {});
      // The second cloud is optional (X9): a failure (no second cloud, or the call throws)
      // hides the row and shows no error. A bridge that answers with anything else (an old
      // backend, or a test double) leaves no row too.
      const mirrorStatus = await call<MirrorStatus>(bridge, "mirror-status", {}).catch(() => null);
      setMirror(mirrorStatus && Array.isArray(mirrorStatus.games) && Array.isArray(mirrorStatus.pending) ? mirrorStatus : null);
      const loaded = await Promise.all(
        games.map(async (g): Promise<GameRow> => {
          const status = await call<StatusData>(bridge, "status", {
            game: g.game,
            ...slotArgs(slot),
          }).catch(() => undefined);
          if (!status) {
            const before = shown.current.find((row) => row.game === g.game);
            return { ...g, pending: before?.pending ?? null };
          }
          return { ...g, pending: status.pending ?? null };
        }),
      );
      shown.current = loaded;
      setRows(loaded);
      setError(null);
    } catch (e) {
      setError(message(e));
    }
  }, [bridge, slot]);

  const syncMirror = useCallback(async () => {
    setMirrorBusy(true);
    try {
      await call(bridge, "mirror-sync", {});
    } catch {
      // A failed sync leaves the row as it was; the reload below re-reads the status.
    } finally {
      setMirrorBusy(false);
    }
    await load();
  }, [bridge, load]);

  useEffect(() => {
    void load();
  }, [load]);

  const go = (next: Route) => {
    setError(null);
    setNotice(null);
    setAnswered(null);
    setRoute(next);
  };
  const home = (initial?: string) => {
    go({ view: "games", initial });
    void load();
  };

  switch (route.view) {
    case "games":
      return (
        <GamesView
          games={rows}
          error={error}
          initial={route.initial}
          onOpen={(game) => go({ view: "timeline", game })}
          onPending={() => go({ view: "pending" })}
          onSignIn={() => go({ view: "signin" })}
          onAddGames={() => go({ view: "add-games" })}
          mirror={mirror}
          mirrorBusy={mirrorBusy}
          onSync={() => void syncMirror()}
        />
      );
    case "add-games":
      return (
        <AddGamesRoute
          bridge={bridge}
          added={addedOverrides}
          setAdded={setAddedOverrides}
          onBack={() => home("add-games")}
        />
      );
    case "pending":
      return (
        <PendingView
          choices={rows.flatMap((r) => (r.pending ? [r.pending] : []))}
          onOpen={(choice) => go({ view: "choice", choice, from: "pending" })}
          onBack={() => home("pending")}
        />
      );
    case "choice": {
      const { choice } = route;
      const back = () => (route.from === "pending" ? go({ view: "pending" }) : home(`game:${choice.game}`));
      const off = answering || answered === choice.game;
      const answer = (a: Answer) => {
        if (answerInFlight.current || off) return;
        answerInFlight.current = true;
        setAnswering(true);
        setError(null);
        setNotice(null);
        void choose(bridge, { game: choice.game, pending: true }, a, slot).then(
          (r) => {
            setError(null);
            setNotice(r.message);
            setAnswered(choice.game);
            void load();
          },
          (e) => setError(message(e)),
        ).finally(() => {
          answerInFlight.current = false;
          setAnswering(false);
        });
      };
      return choice.kind === "conflict" ? (
        <ConflictView choice={choice} error={error} notice={notice} busy={off} onAnswer={answer} onBack={back} />
      ) : (
        <HeldView
          game={choice.game}
          held={choice.held ?? { device: "another machine", since: choice.time }}
          error={error}
          notice={notice}
          busy={off}
          onAnswer={answer}
          onBack={back}
        />
      );
    }
    case "timeline":
      return (
        <Timeline
          key={route.game}
          bridge={bridge}
          game={route.game}
          slot={slot}
          onSlotChange={setSlot}
          pictureUrl={pictureUrl ?? panelPicture(token)}
          onBack={() => home(`game:${route.game}`)}
        />
      );
    case "signin":
      return <SignIn bridge={bridge} onBack={() => home("signin")} />;
  }
}

function steamRunningMessage(error: unknown) {
  return error instanceof PanelError && error.code === "steam_running"
    ? "Close Steam, then press Add again."
    : message(error);
}

function AddGamesRoute(props: {
  bridge: Bridge;
  added: Readonly<Record<number, boolean>>;
  setAdded: Dispatch<SetStateAction<Record<number, boolean>>>;
  onBack: () => void;
}) {
  const [games, setGames] = useState<SteamGamesData["games"] | null>(null);
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [busyAppId, setBusyAppId] = useState<number | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);

  const load = useCallback(async (refresh = false) => {
    setLoading(true);
    try {
      const data = await call<SteamGamesData>(props.bridge, "steam-games", refresh ? { refresh: true } : {});
      setGames(data.games);
      if (!props.bridge.setLaunchOption) props.setAdded({});
      setError(null);
    } catch (e) {
      setError(message(e));
    } finally {
      setLoading(false);
    }
  }, [props.bridge, props.setAdded]);

  useEffect(() => { void load(); }, [load]);

  const change = useCallback(async (appId: number, remove: boolean) => {
    if (props.bridge.getLaunchOption && props.bridge.setLaunchOption) {
      const current = await props.bridge.getLaunchOption(appId);
      const data = await call<LaunchOptionData>(props.bridge, "launch-option", {
        appid: appId,
        ...(remove ? { remove: true } : {}),
        current,
      });
      await props.bridge.setLaunchOption(appId, data.after ?? "");
    } else {
      const result = await call<InstallWrapData>(props.bridge, "install-wrap", {
        "app-ids": [appId],
        ...(remove ? { remove: true } : {}),
      });
      if (!result.changed.some((row) => row.app_id === appId)) {
        const skipped = result.skipped.find((row) => row.app_id === appId);
        throw new Error(skipped ? `${skipped.name}: ${skipped.reason}` : "Steam did not report a launch option change.");
      }
    }
    props.setAdded((previous) => ({ ...previous, [appId]: !remove }));
  }, [props.bridge, props.setAdded]);

  const act = useCallback(async (appId: number, remove: boolean) => {
    const gameName = games?.find((game) => game.app_id === appId)?.name ?? String(appId);
    setBusy(true);
    setBusyAppId(appId);
    setError(null);
    setNotice(null);
    try {
      await change(appId, remove);
      setNotice(`${remove ? "Removed" : "Added"} ${gameName}.`);
    } catch (e) {
      setError(steamRunningMessage(e));
    } finally {
      setBusy(false);
      setBusyAppId(null);
    }
  }, [change, games]);

  const addMany = useCallback(async (appIds: number[]) => {
    if (appIds.length === 0) return;
    setBusy(true);
    setBusyAppId(null);
    setError(null);
    setNotice(null);
    let succeeded = 0;
    const failures: string[] = [];
    if (!props.bridge.getLaunchOption || !props.bridge.setLaunchOption) {
      try {
        const result = await call<InstallWrapData>(props.bridge, "install-wrap", { "app-ids": appIds });
        const changedIds = new Set(result.changed.map((row) => row.app_id).filter((id) => appIds.includes(id)));
        props.setAdded((previous) => ({ ...previous, ...Object.fromEntries(Array.from(changedIds, (id) => [id, true])) }));
        succeeded = changedIds.size;
        if (succeeded !== appIds.length) {
          failures.push(...result.skipped
            .filter((row) => appIds.includes(row.app_id))
            .map((row) => `${row.name}: ${row.reason}`));
          if (failures.length === 0) failures.push("Steam did not report a launch option change for every selected game.");
        }
      } catch (e) {
        failures.push(steamRunningMessage(e));
      }
    } else {
      for (const appId of appIds) {
        setBusyAppId(appId);
        const name = games?.find((game) => game.app_id === appId)?.name ?? String(appId);
        try {
          await change(appId, false);
          succeeded++;
        } catch (e) {
          failures.push(`${name}: ${steamRunningMessage(e)}`);
          if (e instanceof PanelError && e.code === "steam_running") break;
        }
      }
    }
    setBusy(false);
    setBusyAppId(null);
    if (failures.length) {
      setError(`${succeeded} of ${appIds.length} added. ${failures.join(" ")}`);
    } else {
      setNotice(`Added ${succeeded} game${succeeded === 1 ? "" : "s"} without Steam Cloud.`);
    }
  }, [change, games, props.bridge, props.setAdded]);

  return (
    <AddGamesView
      games={games}
      added={props.added}
      loading={loading}
      busy={busy}
      busyAppId={busyAppId}
      error={error}
      notice={notice}
      onRefresh={() => void load(true)}
      onAdd={(appId) => void act(appId, false)}
      onRemove={(appId) => void act(appId, true)}
      onAddMany={(appIds) => void addMany(appIds)}
      onBack={props.onBack}
    />
  );
}

/**
 * An entry's picture on the panel server: `/picture/<game>/<entry>/<file>`, each segment
 * percent-encoded. Image requests use the token query because an `<img>` cannot send a header.
 */
export function panelPicture(token: string | null | undefined) {
  return (game: string, entry: string, file: string): string => {
    const path = `/picture/${encodeURIComponent(game)}/${encodeURIComponent(entry)}/${encodeURIComponent(file)}`;
    return token ? `${path}?token=${encodeURIComponent(token)}` : path;
  };
}

function Timeline(props: {
  bridge: Bridge;
  game: string;
  slot: Slot | null;
  onSlotChange: (slot: Slot | null) => void;
  pictureUrl: (game: string, entry: string, file: string) => string | null;
  onBack: () => void;
}) {
  const [history, setHistory] = useState<HistoryData | null>(null);
  const [confirm, setConfirm] = useState<string | null>(null);
  const [opener, setOpener] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [restoring, setRestoring] = useState(false);
  const restoreInFlight = useRef(false);
  const { bridge, game, slot } = props;

  const load = useCallback(
    () =>
      call<HistoryData>(bridge, "history", { game, ...slotArgs(slot) }).then(setHistory, (e) =>
        setError(message(e)),
      ),
    [bridge, game, slot],
  );
  useEffect(() => {
    void load();
  }, [load]);

  if (!history) {
    return <LoadingView title={`${game}: history`} error={error} onBack={props.onBack} />;
  }
  return (
    <TimelineView
      history={history}
      pictureUrl={props.pictureUrl}
      confirm={confirm}
      error={error}
      notice={notice}
      restoring={restoring}
      initial={opener ? `restore:${opener}` : undefined}
      slot={slot}
      onSlotChange={props.onSlotChange}
      onAsk={(entry) => {
        if (restoreInFlight.current) return;
        setError(null);
        setConfirm(entry);
        setOpener(entry);
      }}
      onCancel={() => setConfirm(null)}
      onConfirm={() => {
        if (restoreInFlight.current) return;
        const entry = confirm;
        setConfirm(null);
        if (entry) {
          restoreInFlight.current = true;
          setRestoring(true);
          setError(null);
          setNotice(null);
          void restore(bridge, game, entry, slot).then(
            (r) => {
              setError(null);
              setNotice(r.message);
              return load();
            },
            (e) => { setNotice(null); setError(message(e)); },
          ).finally(() => {
            restoreInFlight.current = false;
            setRestoring(false);
          });
        }
      }}
      onBack={props.onBack}
    />
  );
}

function SignIn(props: { bridge: Bridge; onBack: () => void }) {
  const [prompt, setPrompt] = useState<SignInPrompt | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [finishing, setFinishing] = useState(false);
  const [done, setDone] = useState<SetupData | null>(null);
  // The services whose sign-in is starting. The other one can still be picked: it takes over.
  const [picking, setPicking] = useState<readonly string[]>([]);
  const picksInFlight = useRef(new Set<string>());
  // Each sign-in shown is one session; an answer for a session the person has left is dropped.
  const session = useRef(0);
  useEffect(() => () => { session.current += 1; }, []);
  const finish = useCallback(
    (shown: SignInPrompt, code?: string) => {
      const mine = session.current;
      setFinishing(true);
      setError(null);
      finishSignIn(props.bridge, shown.service === "dropbox" ? "dropbox" : "gdrive", code).then(
        (data) => mine === session.current && setDone(data),
        (e) => mine === session.current && setError(message(e)),
      ).finally(() => mine === session.current && setFinishing(false));
    },
    [props.bridge],
  );
  const show = (next: SignInPrompt | null) => {
    session.current += 1;
    setPrompt(next);
    setDone(null);
    setFinishing(false);
    setError(null);
    // Google's device flow finishes by itself once the code is entered on the phone.
    if (next?.service === "gdrive") finish(next);
  };
  return (
    <SignInView
      prompt={prompt}
      error={error}
      finishing={finishing}
      done={done}
      picking={picking}
      onPick={(service) => {
        if (picksInFlight.current.has(service)) return;
        picksInFlight.current.add(service);
        setPicking([...picksInFlight.current]);
        const mine = ++session.current;
        setError(null);
        signIn(props.bridge, service).then(
          (next) => mine === session.current && show(next),
          (e) => mine === session.current && setError(message(e)),
        ).finally(() => {
          picksInFlight.current.delete(service);
          setPicking([...picksInFlight.current]);
        });
      }}
      onFinish={(code) => prompt && finish(prompt, code)}
      onBack={() => (prompt ? show(null) : props.onBack())}
    />
  );
}
