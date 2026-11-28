import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { api, errorMessage, inTauri, installedHotkeyAfterSave, tildify, type LocalModelProgress, type LocalModelStatus, type RecoveryStatus, type Reports, type Review, type ScheduledTask, type Settings, type Shortcut } from "./api";
import { appVersion, canCheckForUpdates, checkAndInstall, useUpdateState } from "./updates";
import { Sheet, TOO_LONG, prettyHotkey, shortcutLengthIssue } from "./ui";

const KEY_NAMES: Record<string, string> = { " ": "Space", ArrowUp: "Up", ArrowDown: "Down", ArrowLeft: "Left", ArrowRight: "Right" };

function comboFromEvent(e: React.KeyboardEvent): string | null {
  if (["Meta", "Control", "Alt", "Shift"].includes(e.key)) return null;
  const mods = [e.ctrlKey && "Control", e.altKey && "Alt", e.shiftKey && "Shift", e.metaKey && "Super"].filter(Boolean);
  if (mods.length === 0) return null;
  let key = e.code.startsWith("Key") ? e.code.slice(3) : e.code.startsWith("Digit") ? e.code.slice(5) : e.code;
  key = KEY_NAMES[e.key] ?? key;
  return [...mods, key].join("+");
}

type SaveState = { k: "idle" } | { k: "saving" } | { k: "failed"; message: string };
type ShortcutEditorState =
  | { k: "list" }
  | { k: "editing"; list: Shortcut[]; index: number; showLengthError: boolean };
type FolderPicker = typeof api.pickFolder;
type BeginModelOperation = () => (() => void) | null;

/** Everything a Settings tab can use. */
type TabContext = {
  settings: Settings;
  persist: (s: Settings) => Promise<boolean>;
  beginModelOperation: BeginModelOperation;
  pickFolder: FolderPicker;
  shortcutEditor: ShortcutEditorState;
  setShortcutEditor: (editor: ShortcutEditorState) => void;
  activeTasks: number | null;
  onReview: (task: Review) => void;
};

/** 16px line icons, drawn in the current text color. */
const ICONS = {
  plus: <path d="M8 3.5v9M3.5 8h9" />,
  minus: <path d="M3.5 8h9" />,
  general: <><circle cx="8" cy="8" r="2.2" /><path d="M8 1.5v2M8 12.5v2M1.5 8h2M12.5 8h2M3.4 3.4l1.4 1.4M11.2 11.2l1.4 1.4M3.4 12.6l1.4-1.4M11.2 4.8l1.4-1.4" /></>,
  scheduled: <><circle cx="8" cy="8" r="6" /><path d="M8 4.5V8l2.5 1.5" /></>,
  shortcuts: <path d="M9 1.5 3.5 9H8l-1 5.5L12.5 7H8z" />,
  folders: <path d="M1.75 4.25c0-.7.55-1.25 1.25-1.25h3l1.5 1.5H13c.7 0 1.25.55 1.25 1.25v6c0 .7-.55 1.25-1.25 1.25H3c-.7 0-1.25-.55-1.25-1.25z" />,
  keyboard: <><rect x="1.5" y="4" width="13" height="8" rx="1.5" /><path d="M4 7h.01M6.5 7h.01M9 7h.01M11.5 7h.01M5 9.5h6" /></>,
  power: <><path d="M8 1.75V7.5" /><path d="M4.6 3.6a5.25 5.25 0 1 0 6.8 0" /></>,
  mic: <><rect x="5.75" y="1.5" width="4.5" height="8" rx="2.25" /><path d="M3.5 7.5a4.5 4.5 0 0 0 9 0M8 12v2.5" /></>,
  update: <><path d="M13.5 8A5.5 5.5 0 1 1 11.9 4.1" /><path d="M13.5 2v3h-3" /></>,
  shield: <path d="M8 1.75 2.75 3.75V7.5c0 3.1 2.2 5.6 5.25 6.75 3.05-1.15 5.25-3.65 5.25-6.75V3.75z" />,
  tag: <><path d="M1.75 8.4V2.75c0-.55.45-1 1-1H8.4l5.85 5.85-6.65 6.65z" /><circle cx="5" cy="5" r="1" /></>,
} as const;

function Icon({ name }: { name: keyof typeof ICONS }) {
  return <svg className="icon" width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">{ICONS[name]}</svg>;
}

/** Settings sections, in sidebar order. Add a tab by adding an entry here. */
const TABS = [
  {
    id: "general", label: "General", icon: "general",
    badge: () => null,
    render: (c: TabContext) => <GeneralTab settings={c.settings} persist={c.persist} beginModelOperation={c.beginModelOperation} />,
  },
  {
    id: "scheduled", label: "Scheduled", icon: "scheduled",
    badge: (c: TabContext) => c.activeTasks || null,
    render: (c: TabContext) => <ScheduledTab onReview={c.onReview} />,
  },
  {
    id: "shortcuts", label: "Shortcuts", icon: "shortcuts",
    badge: (c: TabContext) => c.settings.shortcuts.length || null,
    render: (c: TabContext) => <ShortcutsTab settings={c.settings} persist={c.persist} editor={c.shortcutEditor} setEditor={c.setShortcutEditor} />,
  },
  {
    id: "folders", label: "Folders", icon: "folders",
    badge: () => null,
    render: (c: TabContext) => <FoldersTab settings={c.settings} persist={c.persist} pickFolder={c.pickFolder} />,
  },
] as const satisfies readonly {
  id: string; label: string; icon: keyof typeof ICONS;
  badge: (c: TabContext) => number | null; render: (c: TabContext) => React.ReactNode;
}[];
type Tab = (typeof TABS)[number]["id"];

/** A titled group of rows on a soft card, like System Settings. */
function Group({ title, action, foot, children }: { title: string; action?: React.ReactNode; foot?: React.ReactNode; children: React.ReactNode }) {
  return <section className="group">
    <div className="group-head">
      <h3 className="group-title">{title}</h3>
      {action}
    </div>
    <ul className="group-rows">{children}</ul>
    {foot && <p className="group-foot">{foot}</p>}
  </section>;
}

/** One setting: an optional icon, a label with a short description, and its control. */
function Row({ icon, label, htmlFor, description, children, className, style }: {
  icon?: keyof typeof ICONS; label?: React.ReactNode; htmlFor?: string; description?: React.ReactNode;
  children?: React.ReactNode; className?: string; style?: React.CSSProperties;
}) {
  return <li className={className ? `row ${className}` : "row"} style={style}>
    {icon && <span className="row-icon"><Icon name={icon} /></span>}
    {label !== undefined && <div className="row-copy">
      {htmlFor ? <label className="row-label" htmlFor={htmlFor}>{label}</label> : <span className="row-label">{label}</span>}
      {description && <span className="row-desc">{description}</span>}
    </div>}
    {children}
  </li>;
}

const ACTIVE_SERIES: ScheduledTask["series"][] = ["active", "paused", "firstRunPending", "needsReview"];
const isActiveTask = (task: ScheduledTask) => ACTIVE_SERIES.includes(task.series);
const isWaitingTask = (task: ScheduledTask) => task.series === "active" && task.occurrence === "waiting";

type StatusLabel = [label: string, tone: string];
const SERIES_LABELS: Record<ScheduledTask["series"], StatusLabel> = {
  active: ["Scheduled", "ok"],
  paused: ["Paused", "muted"],
  completed: ["Done", "muted"],
  stopped: ["Stopped", "muted"],
  failed: ["Failed", "warn"],
  firstRunPending: ["First run pending", "ok"],
  needsReview: ["Needs review", "warn"],
};
const OCCURRENCE_LABELS: Record<ScheduledTask["occurrence"], StatusLabel | null> = {
  waiting: null,
  finished: null,
  running: ["Running", "ok"],
  resultUnsaved: ["Result unsaved", "warn"],
};

function RecoveryNotice() {
  const [reviewed, setReviewed] = useState(false);
  const [recovery, setRecovery] = useState<Extract<RecoveryStatus, { status: "needs_review" }> | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [working, setWorking] = useState(false);
  const actionRef = useRef<HTMLButtonElement>(null);
  const messageRef = useRef<HTMLParagraphElement>(null);
  const generation = useRef(0);
  useEffect(() => {
    let alive = true;
    const refresh = () => {
      const started = ++generation.current;
      return api.recoveryStatus().then((next) => {
        if (alive && started === generation.current && next.status !== "busy") {
          setRecovery(next.status === "needs_review" ? next : null);
          setError(null);
        }
      }).catch((e) => { if (alive && started === generation.current) setError(errorMessage(e)); });
    };
    void refresh();
    const timer = window.setInterval(refresh, 2000);
    return () => { alive = false; clearInterval(timer); };
  }, []);
  const review = async () => {
    if (working) return;
    setWorking(true);
    try {
      await api.acknowledgeRecovery();
      ++generation.current; // ignore polls started before the acknowledgement
      setRecovery(null); setError(null); setReviewed(true);
      requestAnimationFrame(() => messageRef.current?.focus());
    } catch (e) {
      setError(errorMessage(e));
      actionRef.current?.focus();
    } finally { setWorking(false); }
  };
  return <div className="settings-note recovery-notice">
    <p ref={messageRef} tabIndex={-1} role={recovery || error ? "alert" : "status"}>
      {recovery ? `Interrupted operation “${recovery.command}”. ${recovery.acknowledged} steps acknowledged. Check the files below, then choose Mark as reviewed in Settings → Scheduled to allow new changes. No action was retried.` : error ? "Recovery status unavailable." : reviewed ? "Recovery evidence archived. New changes are allowed." : ""}
      {error && ` ${error}`}
    </p>
    {recovery && <>
      {recovery.reason && <p className="hint">{recovery.reason}</p>}
      {recovery.inFlight && <pre>{JSON.stringify(recovery.inFlight, null, 2)}</pre>}
      <button ref={actionRef} className="link" aria-disabled={working} onClick={() => void review()}>{working ? "Archiving…" : "Mark as reviewed"}</button>
      <p className="hint">The recovery journal will be archived beside the original. Review does not retry or undo the interrupted step.</p>
    </>}
  </div>;
}

function ScheduledTab({ onReview }: { onReview: (task: Review) => void }) {
  const [tasks, setTasks] = useState<ScheduledTask[]>([]);
  const [pollError, setPollError] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [working, setWorking] = useState<number | null>(null);
  const [stoppingRun, setStoppingRun] = useState<string | null>(null);
  const [showing, setShowing] = useState<"active" | "done">("active");
  const generation = useRef(0);
  const aliveRef = useRef(true);
  useEffect(() => {
    aliveRef.current = true;
    const refresh = () => {
      const started = ++generation.current;
      return Promise.all([api.scheduledTasks(), api.schedulerNotice()]).then(([next, message]) => {
        if (aliveRef.current && started === generation.current) {
          setTasks(next);
          setNotice(message);
          setLoading(false);
          setPollError(null);
        }
      }).catch((e) => {
        if (aliveRef.current && started === generation.current) {
          setPollError(errorMessage(e));
          setLoading(false);
        }
      });
    };
    void refresh();
    const timer = window.setInterval(refresh, 2000);
    return () => { aliveRef.current = false; clearInterval(timer); };
  }, []);
  const act = async (id: number, action: (id: number) => Promise<void>) => {
    setWorking(id);
    setActionError(null);
    try {
      await action(id);
      const started = ++generation.current;
      const next = await api.scheduledTasks();
      if (aliveRef.current && started === generation.current) {
        setTasks(next);
        setLoading(false);
        setPollError(null);
      }
    } catch (e) {
      if (aliveRef.current) setActionError(errorMessage(e));
    } finally {
      if (aliveRef.current) setWorking(null);
    }
  };
  const stopRun = async (task: ScheduledTask, run: string) => {
    setStoppingRun(run);
    setActionError(null);
    try {
      await api.stopExecution(task.id, task.due);
      ++generation.current;
    } catch (e) {
      if (aliveRef.current) {
        setStoppingRun((current) => current === run ? null : current);
        setActionError(errorMessage(e));
      }
    }
  };
  const error = actionError ?? pollError;
  const when = (task: ScheduledTask) => {
    const at = new Date(task.due).toLocaleString(undefined, { weekday: "short", month: "short", day: "numeric", hour: "numeric", minute: "2-digit" });
    if (!task.repeat) return at;
    const every = `${task.repeat[0].toUpperCase()}${task.repeat.slice(1)}`;
    return isWaitingTask(task) ? `${every} · next ${at}` : every;
  };
  const active = tasks.filter(isActiveTask).reverse();
  const done = tasks.filter((t) => !isActiveTask(t)).reverse();
  const shown = showing === "active" ? active : done;
  const button = (task: ScheduledTask, label: string, busy: string, action: (id: number) => Promise<void>) =>
    <button className="link" disabled={working !== null} onClick={() => void act(task.id, action)}>{working === task.id ? busy : label}</button>;
  return <>
    <div className="segments" role="group" aria-label="Show tasks">
      {([["active", "Active", active.length], ["done", "Done", done.length]] as const).map(([id, label, count]) =>
        <button key={id} aria-pressed={showing === id} onClick={() => setShowing(id)}>{label} <span className="count">{count}</span></button>)}
    </div>
    <RecoveryNotice />
    {notice && <p className="settings-note warn" role="status">{notice}</p>}
    {error && <p className="settings-note warn" role="alert">{error}</p>}
    {loading ? <p className="quiet">Loading scheduled tasks…</p> : shown.length === 0 ? <div className="empty">
      <span className="empty-icon"><Icon name="scheduled" /></span>
      {showing === "active" ? <>
        <p className="empty-title">Nothing scheduled</p>
        <p className="empty-desc">End a command with a time to run it later.</p>
        <p className="empty-examples"><kbd>at 9 pm</kbd><kbd>in 3 hours</kbd><kbd>every 3 days</kbd></p>
      </> : <>
        <p className="empty-title">No finished tasks yet</p>
        <p className="empty-desc">Tasks that ran or were stopped show up here.</p>
      </>}
    </div> :
      <ul className="group-rows tasks-list">{shown.map((task) => {
        const seriesLabel = SERIES_LABELS[task.series];
        const [status, tone] = task.series === "firstRunPending" && task.occurrence === "running"
          ? seriesLabel : OCCURRENCE_LABELS[task.occurrence] ?? seriesLabel;
        const run = `${task.id}-${task.due}`;
        return <li className="row task" key={task.id}>
          <span className="row-icon"><Icon name={task.repeat ? "update" : "scheduled"} /></span>
          <div className="row-copy">
            <span className="row-label task-command">{task.command}</span>
            <span className="row-desc">{when(task)}</span>
            {task.summary && <span className="row-desc task-summary">{task.summary}</span>}
            {task.series === "needsReview" && <span className="row-desc">{task.repeat ? "Review it to keep this task" : "Schedule it again to keep this task"}</span>}
            <span className="task-actions">
              {task.occurrence === "running" && task.series !== "firstRunPending" && <button type="button" className="link" disabled={stoppingRun === run} onClick={() => void stopRun(task, run)}>
                {stoppingRun === run ? "Stopping…" : "Stop this run"}
              </button>}
              {task.repeat && isWaitingTask(task) && button(task, "Pause", "Pausing…", api.pauseScheduledTask)}
              {task.series === "paused" && button(task, "Resume", "Resuming…", api.resumeScheduledTask)}
              {(isWaitingTask(task) || task.series === "paused") && button(task, task.repeat ? "Stop repeating" : "Cancel task", "Stopping…", api.cancelScheduledTask)}
              {task.repeat && (task.series === "stopped" || task.series === "failed") && button(task, "Move to active", "Moving…", api.resumeScheduledTask)}
              {task.series === "needsReview" && task.repeat && task.occurrence !== "running" &&
                <button className="link" disabled={working !== null} onClick={() => onReview({ id: task.id, command: task.command, choices: task.choices ?? {} })}>Review</button>}
              {task.series === "needsReview" && task.occurrence !== "running" && button(task, "Remove", "Removing…", api.cancelScheduledTask)}
            </span>
          </div>
          <span className={`pill ${tone}`}>{status}</span>
        </li>;
      })}</ul>}
  </>;
}

/** The Settings tab bar, on the title row to the right of "Settings". */
function SettingsTabs({ value, busy, context, onSelect }: { value: Tab; busy: boolean; context: TabContext; onSelect: (tab: Tab) => void }) {
  const ref = useRef<HTMLDivElement>(null);
  const [indicator, setIndicator] = useState<{ left: number; width: number } | null>(null);
  const [animate, setAnimate] = useState(false);
  useLayoutEffect(() => {
    const element = ref.current;
    if (!element) return;
    const measure = () => {
      const selected = element.querySelector<HTMLButtonElement>('[aria-selected="true"]');
      if (selected) setIndicator({ left: selected.offsetLeft, width: selected.offsetWidth });
    };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    const frame = requestAnimationFrame(() => setAnimate(true));
    return () => { observer.disconnect(); cancelAnimationFrame(frame); };
  }, [value]);
  return <div className="tabs" role="tablist" aria-label="Settings sections" ref={ref}>
    {indicator && <span className="tab-highlight" data-animate={animate || undefined} aria-hidden="true" style={indicator} />}
    {TABS.map((tab, index) => {
      const badge = tab.badge(context);
      return <button key={tab.id} role="tab" id={`settings-tab-${tab.id}`}
        aria-selected={value === tab.id} aria-disabled={busy} aria-controls="settings-panel"
        tabIndex={value === tab.id ? 0 : -1} onClick={() => onSelect(tab.id)}
        onKeyDown={(event) => {
          if (busy) return;
          const next = event.key === "ArrowRight" ? (index + 1) % TABS.length
            : event.key === "ArrowLeft" ? (index + TABS.length - 1) % TABS.length
            : event.key === "Home" ? 0 : event.key === "End" ? TABS.length - 1 : null;
          if (next === null) return;
          event.preventDefault();
          onSelect(TABS[next].id);
          ref.current?.querySelectorAll<HTMLButtonElement>('[role="tab"]')[next]?.focus();
        }}>
        <Icon name={tab.icon} />
        <span className="tab-label">{tab.label}</span>
        {badge !== null && <span className="tab-badge" aria-label={`${badge}`}>{badge}</span>}
      </button>;
    })}
  </div>;
}

/** Settings save as they change: no Save button. */
export function SettingsView({
  settings,
  onSaved,
  onClose,
  onReview,
  beginOperation,
}: {
  settings: Settings;
  onSaved: (s: Settings) => void;
  onClose: () => void;
  /** Leaves Settings to preview a needs-review task's command again. */
  onReview: (task: Review) => void;
  beginOperation: () => () => void;
}) {
  const [tab, setTab] = useState<Tab>("general");
  const [save, setSave] = useState<SaveState>({ k: "idle" });
  const [auxiliary, setAuxiliary] = useState<"picking" | "model" | null>(null);
  const [shortcutEditor, setShortcutEditor] = useState<ShortcutEditorState>({ k: "list" });
  const [activeTasks, setActiveTasks] = useState<number | null>(null);
  const operation = useRef<"saving" | "picking" | "model" | null>(null);
  const busy = save.k === "saving" || auxiliary !== null;

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" && operation.current === null) {
        e.preventDefault();
        onClose();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);

  // The sidebar's count of active scheduled tasks.
  useEffect(() => {
    let alive = true;
    const refresh = () => api.scheduledTasks()
      .then((tasks) => { if (alive) setActiveTasks(tasks.filter(isActiveTask).length); })
      .catch(() => {});
    void refresh();
    const timer = window.setInterval(refresh, 4000);
    return () => { alive = false; clearInterval(timer); };
  }, []);

  const persist = async (next: Settings): Promise<boolean> => {
    if (operation.current !== null) return false;
    operation.current = "saving";
    const release = beginOperation();
    const focused = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    setSave({ k: "saving" });
    try {
      onSaved(await api.saveSettings(next));
      setSave({ k: "idle" });
      return true;
    } catch (e) {
      const hotkey = installedHotkeyAfterSave(e);
      if (hotkey !== undefined && hotkey !== settings.hotkey) onSaved({ ...settings, hotkey });
      setSave({ k: "failed", message: errorMessage(e) });
      return false;
    } finally {
      operation.current = null;
      release();
      requestAnimationFrame(() => {
        if (focused?.isConnected && document.activeElement === document.body && !focused.matches(":disabled")) focused.focus();
      });
    }
  };

  const beginAuxiliaryOperation = (kind: "picking" | "model") => {
    if (operation.current !== null) return null;
    operation.current = kind;
    setAuxiliary(kind);
    const release = beginOperation();
    return () => {
      operation.current = null;
      setAuxiliary(null);
      release();
    };
  };

  const pickFolder: FolderPicker = async (options) => {
    const release = beginAuxiliaryOperation("picking");
    if (!release) return null;
    try {
      return await api.pickFolder(options);
    } finally {
      release();
    }
  };

  const context: TabContext = {
    settings, persist, beginModelOperation: () => beginAuxiliaryOperation("model"),
    pickFolder, activeTasks, shortcutEditor, setShortcutEditor, onReview,
  };
  const current = TABS.find((t) => t.id === tab)!;

  return (
    <Sheet
      title="Settings"
      aside={<SettingsTabs value={tab} busy={busy} context={context} onSelect={(id) => { if (operation.current === null) setTab(id); }} />}
      bodyClass="settings-body"
      foot={save.k === "failed" ? <span className="warn" role="alert">{save.message}</span> : "Esc to go back."}
      footRight={
        <button className="link" disabled={busy} onClick={() => { if (operation.current === null) onClose(); }}>
          Done
        </button>
      }
    >
      <fieldset key={tab} id="settings-panel" role="tabpanel" tabIndex={0} aria-labelledby={`settings-tab-${tab}`} className="tab-panel" disabled={busy} aria-busy={busy && auxiliary !== "model"}>
        {current.render(context)}
      </fieldset>
    </Sheet>
  );
}

type TabProps = { settings: Settings; persist: (s: Settings) => Promise<boolean> };

type LocalModelProps = TabProps & { beginModelOperation: BeginModelOperation };

function GeneralTab({ settings, persist, beginModelOperation }: LocalModelProps) {
  const [recording, setRecording] = useState(false);
  const [linkError, setLinkError] = useState<string | null>(null);
  return <>
    <Group title="Startup">
      <Row icon="keyboard" label="Open Voxi" description={recording ? "Press the new keys, or Esc to keep the current ones." : "Press this anywhere to open the command box."}>
        <button
          className={recording ? "hotkey recording" : "hotkey"}
          onClick={() => setRecording(true)}
          onBlur={() => setRecording(false)}
          title="Click, then press new keys. Avoid Fn, which Wispr Flow uses."
          onKeyDown={(e) => {
            if (!recording) return;
            e.preventDefault();
            e.stopPropagation(); // Esc here cancels recording, not Settings.
            if (e.key === "Escape") return setRecording(false);
            const combo = comboFromEvent(e);
            if (combo) {
              setRecording(false);
              persist({ ...settings, hotkey: combo });
            }
          }}
        >
          {recording ? "Press new keys" : settings.hotkey ? prettyHotkey(settings.hotkey) : "Set hotkey"}
        </button>
      </Row>
      <Row icon="power" label="Open at login" htmlFor="login" description="Start Voxi in the menu bar when you log in.">
        <input
          id="login"
          className="switch"
          type="checkbox"
          checked={settings.startAtLogin}
          onChange={(e) => persist({ ...settings, startAtLogin: e.target.checked })}
        />
      </Row>
      <Row icon="general" label="Show in menu bar" htmlFor="menu-bar-icon" description={settings.showMenuBarIcon
        ? "Click the icon to open Voxi."
        : `Use ${settings.hotkey ? prettyHotkey(settings.hotkey) : "your hotkey"} to open Voxi.`}>
        <input
          id="menu-bar-icon"
          className="switch"
          type="checkbox"
          checked={settings.showMenuBarIcon}
          // Hidden only while a hotkey can open Voxi; Voxi has no Dock icon.
          disabled={!settings.hotkey && settings.showMenuBarIcon}
          onChange={(e) => persist({ ...settings, showMenuBarIcon: e.target.checked })}
        />
      </Row>
    </Group>
    <Group title="Dictation" foot={linkError ? <span className="warn" role="alert">{linkError}</span> : "Requires Apple silicon and macOS 15 or later. Other dictation apps work too."}>
      <Row icon="mic" label={<>Hex by Anomaly <span className="pill">Recommended</span></>} description="Free, open source dictation that runs on your Mac.">
        <button className="secondary small" onClick={() => { setLinkError(null); api.openHex().catch((e) => setLinkError(errorMessage(e))); }}>Get Hex</button>
      </Row>
    </Group>
    <LocalModelGroup settings={settings} persist={persist} beginModelOperation={beginModelOperation} />
    <Group title="Updates">
      <UpdatesRow />
    </Group>
    <Group title="Privacy">
      <ReportsRow />
    </Group>
  </>;
}

const mb = (bytes: number) => (bytes / 1_000_000).toFixed(1);

function LocalModelGroup({ settings, persist, beginModelOperation }: LocalModelProps) {
  const [status, setStatus] = useState<LocalModelStatus | null>(null);
  const [progress, setProgress] = useState<LocalModelProgress | null>(null);
  const [action, setAction] = useState<"status" | "download" | "remove" | null>(null);
  const [note, setNote] = useState<string | null>(null);
  const mounted = useRef(false);
  const actionButton = useRef<HTMLButtonElement>(null);

  useEffect(() => {
    mounted.current = true;
    let disposed = false;
    api.localModelStatus().then((result) => {
      if (!disposed) setStatus(result);
    }).catch((e) => {
      if (!disposed) setNote(errorMessage(e));
    });

    const onProgress = (payload: LocalModelProgress) => {
      if (!disposed) setProgress(payload);
    };
    const onMockProgress = (event: Event) => onProgress((event as CustomEvent<LocalModelProgress>).detail);
    const subscription = inTauri
      ? listen<LocalModelProgress>("local-model-progress", ({ payload }) => onProgress(payload)).catch(() => undefined)
      : undefined;
    if (!inTauri) window.addEventListener("local-model-progress", onMockProgress);

    return () => {
      mounted.current = false;
      disposed = true;
      if (subscription) void subscription.then((unlisten) => unlisten?.()).catch(() => {});
      if (!inTauri) window.removeEventListener("local-model-progress", onMockProgress);
    };
  }, []);

  const run = async (kind: NonNullable<typeof action>) => {
    const release = beginModelOperation();
    if (!release) return;
    const restoreFocus = document.activeElement === actionButton.current;
    setAction(kind);
    setNote(null);
    setProgress(null);
    let downloaded = false;
    try {
      const command = kind === "download" ? api.downloadLocalModel : kind === "remove" ? api.removeLocalModel : api.localModelStatus;
      const result = await command();
      if (mounted.current) setStatus(result);
      downloaded = kind === "download";
    } catch (e) {
      if (mounted.current) setNote(errorMessage(e));
    } finally {
      if (mounted.current) setAction(null);
      release();
    }
    if (mounted.current && downloaded && !settings.localModelEnabled) {
      await persist({ ...settings, localModelEnabled: true });
    }
    if (restoreFocus) requestAnimationFrame(() => {
      if (document.activeElement === document.body) actionButton.current?.focus();
    });
  };

  const downloading = action === "download";
  const knownProgress = downloading && progress && progress.total > 0 ? progress : null;
  const fraction = knownProgress ? Math.max(0, Math.min(knownProgress.done / knownProgress.total, 1)) : null;
  const size = `~${mb(status?.sizeBytes || 19_000_000).replace(/\.0$/, "")} MB`;
  let packageDescription: React.ReactNode = "Checking model status…";
  if (downloading) packageDescription = "Downloading and verifying by SHA-256.";
  else if (action === "remove") packageDescription = "Removing the model package…";
  else if (status?.source === "downloaded") packageDescription = `Installed on this Mac (${size}).`;
  else if (status?.source === "none") packageDescription = `Not downloaded (${size}, verified by SHA-256).`;
  else if (status?.source === "env") {
    packageDescription = <span className="local-model-path">VOXI_PLAN_MODEL_DIR{status.path && `: ${tildify(status.path)}`}</span>;
  }

  return <Group title="Local model">
    <Row icon="shield" label="Use local model fallback" htmlFor="local-model" description={
      <span id="local-model-description">Built-in rules and vocabulary packs always run first. The local model privately handles phrasings they miss on this Mac. You’ll preview changes before they run.</span>
    }>
      <input
        id="local-model"
        className="switch"
        type="checkbox"
        aria-describedby="local-model-description"
        checked={settings.localModelEnabled}
        onChange={(e) => persist({ ...settings, localModelEnabled: e.target.checked })}
      />
    </Row>
    <Row icon="update" className="updates" label={<>Model package
      {status?.source === "downloaded" && <span className="pill ok">Ready</span>}
      {status?.source === "env" && <span className="pill">Dev override</span>}
    </>} description={note ? <span className="warn" role="alert">{note}</span> : <span role="status">{packageDescription}</span>}>
      {status?.source === "none" && (
        <button ref={actionButton} className="secondary small" disabled={action !== null} onClick={() => void run("download")}>
          {downloading ? "Downloading…" : "Download"}
        </button>
      )}
      {status?.source === "downloaded" && (
        <button ref={actionButton} className="link remove" disabled={action !== null} onClick={() => void run("remove")}>
          {action === "remove" ? "Removing…" : "Remove"}
        </button>
      )}
      {!status && (note || action === "status") && (
        <button ref={actionButton} className="secondary small" disabled={action !== null} onClick={() => void run("status")}>Retry</button>
      )}
      {downloading && (
        <div className="update-status">
          {knownProgress && <span className="row-desc">{mb(knownProgress.done)} of {mb(knownProgress.total)} MB</span>}
          <div
            className="progress"
            role="progressbar"
            aria-label="Model download"
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={fraction === null ? undefined : Math.round(fraction * 100)}
            data-indeterminate={fraction === null ? "" : undefined}
          >
            <span style={{ width: `${(fraction ?? 0.3) * 100}%` }} />
          </div>
        </div>
      )}
    </Row>
  </Group>;
}

/** The installed version, and a button that fetches and installs the latest
 *  release, with a progress bar and its notes while it downloads. */
function UpdatesRow() {
  const [version, setVersion] = useState("");
  const state = useUpdateState();

  useEffect(() => {
    appVersion().then(setVersion);
  }, []);

  const status =
    state.k === "checking"
      ? "Checking…"
      : state.k === "downloading"
        ? state.total
          ? `Downloading ${state.version}: ${mb(state.done)} of ${mb(state.total)} MB`
          : `Downloading ${state.version}…`
        : state.k === "restarting"
          ? `Installed ${state.version}. Restarting…`
          : state.k === "relaunchFailed"
            ? "Update installed. Quit and reopen Voxi to finish."
            : state.k === "error"
              ? state.message
              : null;
  // Only on a settled result: in-progress states would read "Checking… New commands added."
  const showCommands = state.commandsAdded && (state.k === "latest" || state.k === "error" || state.k === "relaunchFailed");
  const sentence = (text: string) => (/[.!?…]$/.test(text) ? text : `${text}.`);
  const statusWithVocabulary = showCommands ? `${sentence(status ?? "Voxi is up to date.")} New commands added.` : status;
  const fraction = state.k === "downloading" && state.total ? Math.min(state.done / state.total, 1) : null;
  const notes = "notes" in state ? state.notes : [];

  return (
    <Row icon="update" className="updates" label={<>Voxi {version} {state.k === "latest" && <span className="pill ok">Up to date</span>}</>}
      description={<span className={state.k === "error" || state.k === "relaunchFailed" ? "warn" : undefined} role="status">{statusWithVocabulary ?? "Your settings carry over."}</span>}>
      <button className="secondary small" disabled={!canCheckForUpdates(state)} onClick={() => void checkAndInstall()}>
        Check for updates
      </button>
      {(state.k === "downloading" || state.k === "restarting" || notes.length > 0) && (
        <div className="update-status">
          {(state.k === "downloading" || state.k === "restarting") && (
            <div
              className="progress"
              role="progressbar"
              aria-valuemin={0}
              aria-valuemax={100}
              aria-valuenow={fraction === null ? undefined : Math.round(fraction * 100)}
              data-indeterminate={fraction === null && state.k === "downloading" ? "" : undefined}
            >
              <span style={{ width: `${state.k === "restarting" ? 100 : (fraction ?? 0.3) * 100}%` }} />
            </div>
          )}
          {notes.length > 0 && (
            <ul className="notes">
              {notes.map((n) => (
                <li key={n}>{n}</li>
              ))}
            </ul>
          )}
        </div>
      )}
    </Row>
  );
}

/** Wrong-result reports kept on this Mac, with ways to see or clear them. */
function ReportsRow() {
  const [reports, setReports] = useState<Reports | null>(null);
  const [note, setNote] = useState<string | null>(null);

  useEffect(() => {
    api.reportsSummary().then(setReports).catch(() => setReports(null));
  }, []);

  const reportAction = async (run: () => Promise<Reports | void>) => {
    try {
      const r = await run();
      if (r) setReports(r);
      setNote(null);
    } catch (e) {
      setNote(errorMessage(e));
    }
  };

  const count = reports?.count ?? 0;
  return (
    <Row icon="shield" label="Wrong-result reports"
      description={note ? <span className="warn" role="alert">{note}</span>
        : `${count === 0 ? "None" : count} saved. Nothing leaves this Mac.`}>
      <button className="secondary small" disabled={!count} onClick={() => reportAction(api.revealReports)}>Show in Finder</button>
      <button className="link remove" disabled={!count} onClick={() => reportAction(api.clearReports)}>Clear</button>
    </Row>
  );
}

/** Saved phrases that run several commands at once, with one preview and one
 *  undo: "run my usuals" -> move today's screenshots, clear installers. Each
 *  shortcut stays folded to its phrase until opened; Done saves it. */
function ShortcutsTab({ settings, persist, editor, setEditor }: TabProps & {
  editor: ShortcutEditorState;
  setEditor: (editor: ShortcutEditorState) => void;
}) {
  const list = editor.k === "editing" ? editor.list : settings.shortcuts;
  const editing = editor.k === "editing" ? editor.index : null;
  const edit = (index: number, list: Shortcut[], showLengthError = false) => setEditor({ k: "editing", index, list, showLengthError });
  const update = (i: number, s: Shortcut) => edit(i, list.map((x, j) => j === i ? s : x));
  const count = (s: Shortcut) => s.commands.filter((c) => c.trim()).length;

  // Validation applies to the whole list because it is saved together.
  const commit = async (next: Shortcut[]) => {
    if (next.some((s) => shortcutLengthIssue(s).any)) {
      if (editing !== null) edit(editing, list, true);
      return;
    }
    if (await persist({ ...settings, shortcuts: next })) setEditor({ k: "list" });
  };
  const add = () => edit(list.length, [...list, { phrase: "", commands: [] }]);
  const foot = "When Voxi misses a phrase and you then run a command that works, it offers to learn the phrase. Learned phrases appear here too.";

  if (list.length === 0) {
    return <>
      <div className="empty">
        <span className="empty-icon"><Icon name="shortcuts" /></span>
        <p className="empty-title">No shortcuts yet</p>
        <p className="empty-desc">Say “run my usuals” to move today's screenshots and clear old installers, all in one preview.</p>
        <button className="secondary small" onClick={add}>Add shortcut</button>
      </div>
      <p className="group-foot">{foot}</p>
    </>;
  }

  return (
    <Group title="Saved shortcuts" action={editing === null && <button className="link strong" onClick={add}>+ Add</button>} foot={foot}>
      {list.map((s, i) =>
        editing === i ? (
          <ShortcutEditor
            key={i}
            shortcut={s}
            errorId={`shortcut-length-${i}`}
            canSave={!list.some((x) => shortcutLengthIssue(x).any)}
            canRemove={!list.filter((_, j) => j !== i).some((x) => shortcutLengthIssue(x).any)}
            onChange={(next) => update(i, next)}
            showLengthError={editor.k === "editing" && editor.showLengthError}
            onDone={() => commit(list)}
            onRemove={() => commit(list.filter((_, j) => j !== i))}
          />
        ) : (
          <li className="row clickable" key={i}>
            <button className="shortcut-row" onClick={() => {
              // An over-limit row stays open so its error remains visible;
              // collapsing it would hide why the next row's Done is disabled.
              if (editing === null || !list[editing] || !shortcutLengthIssue(list[editing]).any) edit(i, list);
            }}>
              <span className="row-icon"><Icon name="shortcuts" /></span>
              <span className="row-copy">
                <span className="row-label">“{s.phrase || "Untitled"}”</span>
                <span className="row-desc">{s.commands.filter((c) => c.trim()).slice(0, 2).join(" · ") || "No commands yet"}</span>
              </span>
              <span className="pill">{count(s)} {count(s) === 1 ? "command" : "commands"}</span>
              <span className="chevron" aria-hidden="true">›</span>
            </button>
          </li>
        ),
      )}
    </Group>
  );
}

/** One expanded shortcut row. The message is the backend's exact refusal,
 *  linked to whichever field is over the bound; text is never truncated. */
function ShortcutEditor({
  shortcut, errorId, canSave, canRemove, showLengthError, onChange, onDone, onRemove,
}: {
  shortcut: Shortcut;
  errorId: string;
  canSave: boolean;
  canRemove: boolean;
  showLengthError: boolean;
  onChange: (s: Shortcut) => void;
  onDone: () => void;
  onRemove: () => void;
}) {
  const issue = shortcutLengthIssue(shortcut);
  return (
    <li className="row shortcut">
      <div className="shortcut-head">
        <input
          className="phrase"
          value={shortcut.phrase}
          placeholder="run my usuals"
          aria-label="Phrase to say"
          aria-invalid={issue.phrase || undefined}
          aria-describedby={issue.phrase ? errorId : undefined}
          autoFocus={!shortcut.phrase}
          onChange={(e) => onChange({ ...shortcut, phrase: e.target.value })}
        />
        <button className="link strong" disabled={!canSave} onClick={onDone}>
          Done
        </button>
      </div>
      <textarea
        writingsuggestions="false"
        spellCheck={false}
        autoCorrect="off"
        className="plain commands"
        rows={Math.max(2, shortcut.commands.length)}
        placeholder={"move screenshots from today to Screenshots\nclean up Downloads older than 90 days"}
        aria-label="Commands, one per line"
        aria-invalid={issue.commands || undefined}
        aria-describedby={issue.commands ? errorId : undefined}
        value={shortcut.commands.join("\n")}
        onChange={(e) => onChange({ ...shortcut, commands: e.target.value.split("\n") })}
      />
      <p className="shortcut-error hint warn" id={errorId} role="alert">{issue.any || showLengthError ? TOO_LONG : ""}</p>
      <button className="link remove" disabled={!canRemove} onClick={onRemove}>
        Remove shortcut
      </button>
    </li>
  );
}

/** "~/Work" from "/Users/me/Work/", the form allowed_folders returns. */
function shownFolder(path: string, home: string): string {
  const clean = path.replace(/\/+$/, "") || "/";
  if (!home) return clean;
  const h = home.replace(/\/+$/, "");
  if (clean === h) return "~";
  if (clean.startsWith(`${h}/`)) return `~${clean.slice(h.length)}`;
  return clean;
}

/** The four standard folders are always allowed; more can be added. Below
 *  them, the nicknames Voxi knows folders by. */
/** One line of the folder tree: an allowed folder, or one excluded inside it. */
type FolderRule = { path: string; kind: "builtin" | "added" | "excluded" };

const isInside = (child: string, parent: string) => child.startsWith(`${parent}/`);

function FoldersTab({ settings, persist, pickFolder }: TabProps & { pickFolder: FolderPicker }) {
  const [roots, setRoots] = useState<{ settings: Settings; folders: string[]; error?: string } | null>(null);
  const [addedPath, setAddedPath] = useState<string | null>(null);
  const [home, setHome] = useState<string | null>(null);
  const [adding, setAdding] = useState("");
  const [note, setNote] = useState<string | null>(null);
  const extra = settings.extraFolders.filter((f) => f.trim());
  const excluded = settings.excludedFolders.filter((f) => f.trim());

  useEffect(() => {
    // Cleanup invalidates this request when newer settings take over.
    let current = true;
    api.allowedFolders().then((folders) => {
      if (current) setRoots({ settings, folders });
    }).catch((e) => {
      if (current) setRoots({ settings, folders: [], error: errorMessage(e) });
    });
    return () => { current = false; };
  }, [settings]);
  useEffect(() => {
    let alive = true;
    api.homeDir().then((h) => { if (alive) setHome(h); }).catch(() => { if (alive) setHome(""); });
    return () => { alive = false; };
  }, []);

  const resolvedHome = home ?? "";
  const shownOf = (p: string) => shownFolder(p, resolvedHome);
  const currentRoots = roots?.settings === settings ? roots : null;
  const folders = currentRoots?.folders ?? [];
  const missingAddedFolder = addedPath && extra.includes(addedPath) && currentRoots && !currentRoots.error && home !== null
    && !folders.includes(shownOf(addedPath)) ? `Couldn't find “${addedPath}”. Check the path and try again.` : null;
  const folderNote = note ?? currentRoots?.error ?? missingAddedFolder;
  const absolute = (p: string) => (resolvedHome && (p === "~" || p.startsWith("~/")) ? resolvedHome + p.slice(1) : p).replace(/\/$/, "");
  const builtIn = folders.filter((f) => !extra.some((x) => shownOf(x) === f));
  const rules: FolderRule[] = [
    ...builtIn.map((f) => ({ path: absolute(f), kind: "builtin" as const })),
    ...extra.map((f) => ({ path: absolute(f), kind: "added" as const })),
    ...excluded.map((f) => ({ path: absolute(f), kind: "excluded" as const })),
  ];
  // The nearest listed folder that contains `rule`, so the list reads as a tree.
  const parentOf = (rule: FolderRule) =>
    rules.filter((o) => o !== rule && isInside(rule.path, o.path)).sort((a, b) => b.path.length - a.path.length)[0];

  const add = async (path: string) => {
    if (!path) return;
    setAddedPath(null);
    const activeHome = home ?? (await api.homeDir().catch(() => ""));
    const shown = shownFolder(path, activeHome);
    if (folders.includes(shown) || extra.some((x) => shownFolder(x, activeHome) === shown)) {
      setAdding("");
      setNote(`“${shown}” is already allowed.`);
      return;
    }
    if (await persist({ ...settings, extraFolders: [...extra, path] })) {
      setAddedPath(path);
      setAdding("");
      setNote(null);
    }
  };

  // The picker takes focus, which would otherwise close the window.
  const pick = async (options: { title?: string; defaultPath?: string }) => {
    try {
      return await pickFolder(options);
    } catch (e) {
      setNote(`Couldn't open the folder picker: ${errorMessage(e)}`);
      return null;
    }
  };

  const choose = async () => {
    const path = await pick({});
    if (path) await add(path);
  };

  /** − keeps Voxi out of a folder inside `rule`; + lets it back into one. */
  const pickInside = async (rule: FolderRule, mode: "exclude" | "include") => {
    const shown = shownOf(rule.path);
    const picked = await pick({
      title: mode === "exclude" ? `Choose a folder in ${shown} for Voxi to leave alone` : `Choose a folder in ${shown} for Voxi to use again`,
      defaultPath: rule.path,
    });
    if (!picked) return;
    const path = picked.replace(/\/$/, "");
    if (!isInside(path, rule.path)) {
      setNote(`Choose a folder inside “${shown}”.`);
      return;
    }
    if (rules.some((o) => o.path === path)) {
      setNote(`“${shownOf(path)}” is already listed.`);
      return;
    }
    const next = mode === "exclude" ? { ...settings, excludedFolders: [...excluded, path] } : { ...settings, extraFolders: [...extra, path] };
    if (await persist(next)) setNote(null);
  };

  /** Removing an added folder also drops exclusions that only it contained. */
  const remove = (rule: FolderRule) => {
    if (rule.kind === "excluded") {
      void persist({ ...settings, excludedFolders: excluded.filter((x) => absolute(x) !== rule.path) });
      return;
    }
    const stillIncluded = rules.filter((o) => o.kind !== "excluded" && o !== rule);
    const orphaned = (x: string) => isInside(absolute(x), rule.path) && !stillIncluded.some((o) => isInside(absolute(x), o.path));
    void persist({
      ...settings,
      extraFolders: extra.filter((x) => absolute(x) !== rule.path),
      excludedFolders: excluded.filter((x) => !orphaned(x)),
    });
  };

  const renderRule = (rule: FolderRule, depth: number): React.ReactNode[] => {
    const shown = shownOf(rule.path);
    const label = depth > 0 && parentOf(rule) ? shownOf(rule.path).slice(shownOf(parentOf(rule)!.path).length + 1) : shown;
    const isExcluded = rule.kind === "excluded";
    const row = (
      <Row
        key={`${rule.kind}:${rule.path}`}
        className={`compact folder-rule${isExcluded ? " excluded" : ""}`}
        style={{ "--depth": depth } as React.CSSProperties}
        icon="folders"
        label={<span className="pref-folder" title={shown}>{label}</span>}
      >
        {rule.kind === "builtin" && <span className="pill">Built-in</span>}
        {rule.kind === "added" && <span className="pill ok">{depth > 0 ? "Included" : "Added"}</span>}
        {isExcluded && <span className="pill warn">Excluded</span>}
        {isExcluded
          ? <button className="secondary small step" aria-label={`Let Voxi use a folder inside ${shown} again`} title="Include a folder inside this one" onClick={() => pickInside(rule, "include")}><Icon name="plus" /></button>
          : <button className="secondary small step" aria-label={`Keep Voxi out of a folder inside ${shown}`} title="Exclude a folder inside this one" onClick={() => pickInside(rule, "exclude")}><Icon name="minus" /></button>}
        {rule.kind !== "builtin" && (
          <button className="link remove" aria-label={`Remove ${shown}`} onClick={() => remove(rule)}>
            Remove
          </button>
        )}
      </Row>
    );
    const children = rules.filter((o) => parentOf(o) === rule).sort((a, b) => a.path.localeCompare(b.path));
    return [row, ...children.flatMap((child) => renderRule(child, depth + 1))];
  };

  const topLevel = rules.filter((r) => !parentOf(r));

  return <>
    <Group
      title="Allowed folders"
      foot={folderNote
        ? <span className="warn" role="status">{folderNote}</span>
        : "Voxi only changes files inside these folders. Use − to keep it out of a folder inside one, and + to let it back into part of an excluded folder."}
    >
      <Row className="add-row">
        <input
          className="path"
          value={adding}
          placeholder="Add a folder, like /Volumes/External"
          aria-label="Folder path to add"
          onChange={(e) => setAdding(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !e.nativeEvent.isComposing) {
              e.preventDefault();
              add(adding.trim());
            }
          }}
        />
        {adding.trim()
          ? <button className="secondary small" onClick={() => add(adding.trim())}>Add</button>
          : <button className="secondary small" onClick={choose}>Choose…</button>}
      </Row>
      {topLevel.flatMap((rule) => renderRule(rule, 0))}
    </Group>
    <NicknamesGroup settings={settings} persist={persist} pickFolder={pickFolder} />
  </>;
}

/** Your names for folders, so “move it to dev” finds the right one. */
function NicknamesGroup({ settings, persist, pickFolder }: TabProps & { pickFolder: FolderPicker }) {
  const [name, setName] = useState("");
  const [note, setNote] = useState<string | null>(null);

  // The picker takes focus, which would otherwise close the window.
  const choose = async () => {
    const said = name.trim();
    if (!said) return setNote("Type the name you'll say first, like “dev”.");
    try {
      const path = await pickFolder();
      if (path && await persist({ ...settings, nicknames: [...settings.nicknames, { name: said, path }] })) {
        setName("");
        setNote(null);
      }
    } catch (e) {
      setNote(`Couldn't open the folder picker: ${errorMessage(e)}`);
    }
  };

  return (
    <Group title="Nicknames" foot={note ? <span className="warn" role="status">{note}</span> : "Say “move it to dev” and Voxi knows where. It also offers to remember a folder after you pick one."}>
      <Row className="add-row">
        <input
          className="path"
          value={name}
          placeholder="Name to say, like dev"
          aria-label="Nickname to say"
          onChange={(e) => setName(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !e.nativeEvent.isComposing) { e.preventDefault(); choose(); }
          }}
        />
        <button className="secondary small" onClick={choose}>Choose folder…</button>
      </Row>
      {settings.nicknames.map((n) => (
        <Row key={n.name} className="compact" icon="tag" label={`“${n.name}”`} description={tildify(n.path)}>
          <button className="link remove" onClick={() => persist({ ...settings, nicknames: settings.nicknames.filter((x) => x.name !== n.name) })}>
            Remove
          </button>
        </Row>
      ))}
    </Group>
  );
}

// ---- Folder access ---------------------------------------------------------------

/** Asks macOS for every folder up front, so commands never stop to ask. On
 *  first launch this is the welcome page. */
