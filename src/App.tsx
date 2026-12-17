import {
  useEffect,
  useMemo,
  useRef,
  useState,
  type PointerEvent as ReactPointerEvent,
  type MouseEvent as ReactMouseEvent,
} from "react";
import { invoke, convertFileSrc } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import "./App.css";
import { open, save } from "@tauri-apps/plugin-dialog";
import { getCurrentWindow } from "@tauri-apps/api/window";

const MODEL = "qwen3.5:2b";
const EMBED_MODEL = "nomic-embed-text";

type Screenshot = {
  id: number;
  path: string;
  filename: string;
  extracted_text: string;
  created_at: number;
  kind?: "screen" | "audio";
};

type ModelProgress = {
  status: string;
  completed: number;
  total: number;
  model?: string;
};

type StorageStats = {
  total_images: number;
  total_bytes: number;
  oldest: number | null;
  newest: number | null;
};

type ShotInfo = {
  id: number;
  text: string;
  source: "ocr" | "ai" | "none";
  in_captures: boolean;
  created_at: number;
};

type Filter = "all" | "screen" | "audio";

type LicenseStatus = {
  state: "trial" | "licensed" | "expired";
  unverified: boolean;
  trial_ends_at: number;
  secs_left: number;
  email: string;
  key_hint: string;
  last_validated: number;
  grace_days_left: number | null;
  price: string;
  trial_days: number;
};

const isLicenseErr = (e: unknown) => String(e).includes("LICENSE_REQUIRED");
const cleanErr = (e: unknown) =>
  String(e).replace(/^.*?LICENSE_REQUIRED:\s*/, "");

const fmtLeft = (secs: number) => {
  const s = Math.max(0, Math.floor(secs));
  const d = Math.floor(s / 86400);
  const h = Math.floor((s % 86400) / 3600);
  const m = Math.floor((s % 3600) / 60);
  if (d > 0) return `${d}d ${h}h`;
  if (h > 0) return `${h}h ${m}m`;
  return `${Math.max(1, m)}m`;
};

const MAX_ZOOM = 8;
const CLICK_ZOOM = 2.5;

const RETENTION_OPTIONS = [
  { value: 7, label: "7 days" },
  { value: 30, label: "30 days" },
  { value: 90, label: "90 days" },
  { value: 0, label: "Forever" },
];

const isAudioHit = (s: Screenshot) => s.kind === "audio";
const keyOf = (s: Screenshot) => `${s.kind ?? "screen"}-${s.id}`;
const screenIds = (list: Screenshot[]) =>
  list.filter((s) => !isAudioHit(s)).map((s) => s.id);
const monitorOf = (s: Screenshot) => {
  const m = /^monitor_(\d+)_/.exec(s.filename);
  return m ? Number(m[1]) : null;
};

const ICON_PATHS = {
  info: (
    <>
      <circle cx="12" cy="12" r="9" />
      <path d="M12 11v5M12 8h.01" />
    </>
  ),
  edit: <path d="M12 20h9M16.5 3.5a2.1 2.1 0 0 1 3 3L7 19l-4 1 1-4z" />,
  download: (
    <path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4M7 10l5 5 5-5M12 15V3" />
  ),
  trash: (
    <path d="M3 6h18M8 6V4a1 1 0 0 1 1-1h6a1 1 0 0 1 1 1v2M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6M10 11v6M14 11v6" />
  ),
};

function Icon({ name }: { name: keyof typeof ICON_PATHS }) {
  return (
    <svg viewBox="0 0 24 24" aria-hidden="true">
      {ICON_PATHS[name]}
    </svg>
  );
}

function WaveIcon() {
  return (
    <svg className="wave" viewBox="0 0 24 24" aria-hidden="true">
      <path d="M4 10v4M8 6v12M12 3v18M16 8v8M20 11v2" />
    </svg>
  );
}

function Badges({
  shot,
  showMonitor,
}: {
  shot: Screenshot;
  showMonitor: boolean;
}) {
  const mon = monitorOf(shot);
  const audio = isAudioHit(shot);
  return (
    <span className="badges">
      <span className={`badge ${audio ? "badge-audio" : "badge-screen"}`}>
        {audio ? "AUDIO" : "SCREEN"}
      </span>
      {showMonitor && mon !== null && (
        <span className="badge badge-mon">M{mon + 1}</span>
      )}
    </span>
  );
}

const fmtDay = (sec: number) =>
  new Date(sec * 1000).toLocaleDateString("sv-SE");

const fmtBytes = (n: number) =>
  n >= 1024 ** 3
    ? `${(n / 1024 ** 3).toFixed(2)} GB`
    : `${Math.round(n / 1024 ** 2)} MB`;

// PULLLLLLL OLLLAMMMAAAAAAAA ----------

const phaseLabel = (status: string) => {
  if (status.startsWith("pulling manifest")) return "Fetching model info";
  if (status.startsWith("pulling")) return "Downloading AI model";
  if (status.startsWith("verifying")) return "Verifying download";
  if (status.startsWith("writing") || status === "success")
    return "Finishing up";
  return "Preparing AI model";
};

const fmtWhen = (sec: number) =>
  new Date(sec * 1000).toLocaleString([], {
    year: "numeric",
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });

function Thumb({ shot, onOpen }: { shot: Screenshot; onOpen: () => void }) {
  return (
    <button
      type="button"
      className="thumb"
      onClick={onOpen}
      aria-label={`View ${shot.filename}`}
    >
      <img
        src={convertFileSrc(shot.path.replace(/\\\\/g, "\\"), "asset")}
        alt={shot.filename}
        loading="lazy"
      />
      <span className="thumb-icon" aria-hidden="true">
        <svg viewBox="0 0 24 24">
          <path d="M15 3h6v6M9 21H3v-6M21 3l-7 7M3 21l7-7" />
        </svg>
      </span>
    </button>
  );
}

type TrayState = {
  screen: boolean;
  audio: boolean;
  paused: boolean;
  reason: string | null;
};

function TrayPanel() {
  const [st, setSt] = useState<TrayState>({
    screen: false,
    audio: false,
    paused: false,
    reason: null,
  });
  const [busy, setBusy] = useState<"screen" | "audio" | null>(null);
  const [err, setErr] = useState("");

  const [floatOn, setFloatOn] = useState(true);

  const refresh = () => {
    invoke<TrayState>("get_tray_state")
      .then(setSt)
      .catch(() => {});
    invoke<boolean>("get_float_enabled")
      .then(setFloatOn)
      .catch(() => {});
  };

  const toggleFloat = async () => {
    setErr("");
    try {
      await invoke("set_float_enabled", { enabled: !floatOn });
    } catch (e) {
      setErr(cleanErr(e));
    } finally {
      refresh();
    }
  };

  useEffect(() => {
    refresh();
    const t = setInterval(() => {
      if (!document.hidden) refresh();
    }, 1000);
    const onFocus = () => {
      setErr("");
      refresh();
    };
    window.addEventListener("focus", onFocus);
    return () => {
      clearInterval(t);
      window.removeEventListener("focus", onFocus);
    };
  }, []);

  const flip = async (which: "screen" | "audio") => {
    setBusy(which);
    setErr("");
    try {
      if (which === "screen")
        await invoke("toggle_capture", { start: !st.screen });
      else await invoke("toggle_audio_capture", { start: !st.audio });
    } catch (e) {
      setErr(cleanErr(e));
    } finally {
      setBusy(null);
      refresh();
    }
  };

  const live = (st.screen || st.audio) && !st.paused && !st.reason;
  const stateText = st.paused
    ? "Paused"
    : st.reason
      ? "Paused (app in focus)"
      : live
        ? "Active"
        : "Idle";

  const rows = [
    {
      key: "screen" as const,
      on: st.screen,
      title: "Screen",
      sub: st.screen ? "Capturing" : "Off",
      icon: (
        <>
          <rect x="3" y="4" width="18" height="12" rx="2" />
          <path d="M8 20h8M12 16v4" />
        </>
      ),
    },
    {
      key: "audio" as const,
      on: st.audio,
      title: "Audio",
      sub: busy === "audio" ? "Starting…" : st.audio ? "Listening" : "Off",
      icon: (
        <>
          <rect x="9" y="3" width="6" height="11" rx="3" />
          <path d="M5 11a7 7 0 0 0 14 0M12 18v3" />
        </>
      ),
    },
  ];

  return (
    <div className="tray-panel">
      <div className="tray-head">
        <svg className="tray-mark" viewBox="112 112 288 288" aria-hidden="true">
          <defs>
            <linearGradient
              id="tray-n"
              gradientUnits="userSpaceOnUse"
              x1="112"
              y1="150"
              x2="400"
              y2="362"
            >
              <stop offset="0" stopColor="#ff2e93" />
              <stop offset="0.52" stopColor="#7c4dff" />
              <stop offset="1" stopColor="#22e4ff" />
            </linearGradient>
          </defs>
          <g fill="url(#tray-n)">
            <rect x="112" y="112" width="76" height="288" />
            <polygon points="200,112 312,274.4 312,400 200,237.6" />
            <polygon points="324,112 400,112 400,324 324,400" />
          </g>
        </svg>
        <span className="tray-title">Nery</span>
        <span className={`tray-state${live ? " live" : ""}`}>
          <span className="tray-dot" aria-hidden="true" />
          {stateText}
        </span>
      </div>

      {rows.map((r) => (
        <button
          key={r.key}
          type="button"
          role="switch"
          aria-checked={r.on}
          className={`tray-row${r.on ? " on" : ""}`}
          disabled={busy === r.key}
          onClick={() => flip(r.key)}
        >
          <svg viewBox="0 0 24 24" aria-hidden="true">
            {r.icon}
          </svg>
          <span className="tray-row-text">
            <b>{r.title}</b>
            <small>{r.sub}</small>
          </span>
          <span className="tray-switch" aria-hidden="true" />
        </button>
      ))}

      <button
        type="button"
        role="switch"
        aria-checked={floatOn}
        className={`tray-row${floatOn ? " on" : ""}`}
        onClick={toggleFloat}
      >
        <svg viewBox="0 0 24 24" aria-hidden="true">
          <circle cx="12" cy="12" r="9" />
          <circle cx="12" cy="12" r="3" />
        </svg>
        <span className="tray-row-text">
          <b>Floating button</b>
          <small>{floatOn ? "Shown" : "Hidden"}</small>
        </span>
        <span className="tray-switch" aria-hidden="true" />
      </button>

      <button
        type="button"
        className="deep-cancel-btn"
        onClick={() => invoke("set_capture_paused", { paused: !st.paused })}
      >
        {st.paused ? "Resume everything" : "Pause everything"}
      </button>

      {st.reason && !st.paused && (
        <p className="modal-hint warn">
          “{st.reason}” is in focus, so Nery is skipping it.
        </p>
      )}
      {err && <p className="modal-hint warn">{err}</p>}

      <div className="tray-foot">
        <button
          type="button"
          className="deep-index-btn"
          onClick={() => invoke("open_main_window")}
        >
          Open Nery
        </button>
        <button
          type="button"
          className="modal-danger"
          onClick={() => invoke("quit_app")}
          title="Stop capturing and close Nery completely"
        >
          Quit
        </button>
      </div>
    </div>
  );
}

const FLOAT_ICONS = {
  pause: <path d="M8 5v14M16 5v14" />,
  play: <path d="M7 4l13 8-13 8z" />,
  stop: <rect x="6" y="6" width="12" height="12" rx="1.5" />,
  screen: (
    <>
      <rect x="3" y="4" width="18" height="12" rx="2" />
      <path d="M8 20h8M12 16v4" />
    </>
  ),
  audio: (
    <>
      <rect x="9" y="3" width="6" height="11" rx="3" />
      <path d="M5 11a7 7 0 0 0 14 0M12 18v3" />
    </>
  ),
  open: <path d="M15 3h6v6M9 21H3v-6M21 3l-7 7M3 21l7-7" />,
  min: <path d="M5 12h14" />,
  hide: <path d="M6 6l12 12M18 6L6 18" />,
};

const FLOAT_IDLE_MS = 5000;

function NeryMark({ id }: { id: string }) {
  return (
    <svg viewBox="112 112 288 288" aria-hidden="true">
      <defs>
        <linearGradient
          id={id}
          gradientUnits="userSpaceOnUse"
          x1="112"
          y1="150"
          x2="400"
          y2="362"
        >
          <stop offset="0" stopColor="#ff2e93" />
          <stop offset="0.52" stopColor="#7c4dff" />
          <stop offset="1" stopColor="#22e4ff" />
        </linearGradient>
      </defs>
      <g fill={`url(#${id})`}>
        <rect x="112" y="112" width="76" height="288" />
        <polygon points="200,112 312,274.4 312,400 200,237.6" />
        <polygon points="324,112 400,112 400,324 324,400" />
      </g>
    </svg>
  );
}

function FloatPanel() {
  const [st, setSt] = useState<TrayState>({
    screen: false,
    audio: false,
    paused: false,
    reason: null,
  });
  const [busy, setBusy] = useState<"screen" | "audio" | null>(null);
  const [err, setErr] = useState("");
  const [expanded, setExpanded] = useState(true);
  const errTimer = useRef<number | undefined>(undefined);
  const expandedRef = useRef(true);
  const hovering = useRef(false);
  const lastActive = useRef(Date.now());
  const busyRef = useRef(false);
  const errRef = useRef(false);
  busyRef.current = busy !== null;
  errRef.current = err !== "";

  const poke = () => {
    lastActive.current = Date.now();
  };

  const setExp = (next: boolean) => {
    expandedRef.current = next;
    setExpanded(next);
    poke();
    invoke("float_set_collapsed", { collapsed: !next }).catch(() => {});
  };

  const refresh = () =>
    invoke<TrayState>("get_tray_state")
      .then(setSt)
      .catch(() => {});

  useEffect(() => {
    refresh();
    const t = setInterval(() => {
      // While the window is hidden, keep the idle clock fresh so it shows
      // expanded for a few seconds when it comes back.
      if (document.hidden) {
        poke();
        return;
      }
      refresh();
      if (
        expandedRef.current &&
        !hovering.current &&
        !busyRef.current &&
        !errRef.current &&
        Date.now() - lastActive.current >= FLOAT_IDLE_MS
      )
        setExp(false);
    }, 1000);
    return () => {
      clearInterval(t);
      window.clearTimeout(errTimer.current);
    };
  }, []);

  const fail = (e: unknown) => {
    setErr(cleanErr(e));
    window.clearTimeout(errTimer.current);
    errTimer.current = window.setTimeout(() => setErr(""), 6000);
  };

  const run = async (cmd: string, args?: Record<string, unknown>) => {
    try {
      await invoke(cmd, args);
    } catch (e) {
      fail(e);
    } finally {
      refresh();
    }
  };

  const flip = async (which: "screen" | "audio") => {
    setBusy(which);
    setErr("");
    try {
      if (which === "screen")
        await invoke("toggle_capture", { start: !st.screen });
      else await invoke("toggle_audio_capture", { start: !st.audio });
    } catch (e) {
      fail(e);
    } finally {
      setBusy(null);
      refresh();
    }
  };

  // Dragging only starts once the mouse actually moves, so a plain click on
  // the orb still counts as a click (the OS drag loop would swallow it).
  const press = useRef<{ x: number; y: number; drag: boolean } | null>(null);
  const onDown = (e: ReactMouseEvent) => {
    if (e.button !== 0) return;
    press.current = { x: e.clientX, y: e.clientY, drag: false };
  };
  const beginDrag = () => {
    const p = press.current;
    if (!p || p.drag) return;
    p.drag = true;
    invoke("float_start_drag").catch(() => {});
  };
  const onMove = (e: ReactMouseEvent) => {
    poke();
    const p = press.current;
    if (!p || p.drag) return;
    if (e.buttons !== 1) {
      press.current = null;
      return;
    }
    if (Math.hypot(e.clientX - p.x, e.clientY - p.y) > 4) beginDrag();
  };
  const onLeave = (e: ReactMouseEvent) => {
    if (e.buttons === 1) beginDrag();
  };

  const active = st.screen || st.audio;
  const held = st.paused || !!st.reason;
  const live = active && !held;
  const stateText = st.paused
    ? "Paused"
    : st.reason
      ? `Paused: "${st.reason}" is in focus`
      : live
        ? "Capturing"
        : "Idle";
  const tone = `${live ? " live" : ""}${held && active ? " held" : ""}`;

  if (!expanded) {
    return (
      <button
        type="button"
        className={`float-orb${tone}${err ? " err" : ""}`}
        title={`Nery · ${stateText}. Click to expand, drag to move`}
        aria-label="Expand Nery controls"
        onMouseDown={onDown}
        onMouseMove={onMove}
        onMouseLeave={onLeave}
        onClick={() => setExp(true)}
      >
        <NeryMark id="float-orb-n" />
        <span className="fl-dot" aria-hidden="true" />
      </button>
    );
  }

  const Btn = ({
    icon,
    label,
    onClick,
    on,
    disabled,
    danger,
  }: {
    icon: keyof typeof FLOAT_ICONS;
    label: string;
    onClick: () => void;
    on?: boolean;
    disabled?: boolean;
    danger?: boolean;
  }) => (
    <button
      type="button"
      className={`fl-btn${on ? " on" : ""}${danger ? " danger" : ""}`}
      title={label}
      aria-label={label}
      aria-pressed={on === undefined ? undefined : on}
      disabled={disabled}
      onClick={onClick}
    >
      <svg viewBox="0 0 24 24" aria-hidden="true">
        {FLOAT_ICONS[icon]}
      </svg>
    </button>
  );

  return (
    <div
      className={`float-pill${tone}${err ? " err" : ""}`}
      title={err || undefined}
      onMouseEnter={() => {
        hovering.current = true;
        poke();
      }}
      onMouseLeave={() => {
        hovering.current = false;
        poke();
      }}
      onMouseMove={poke}
    >
      <div
        className="fl-grip"
        onMouseDown={onDown}
        onMouseMove={onMove}
        onMouseLeave={onLeave}
        title={`${stateText} · drag to move`}
      >
        <NeryMark id="float-n" />
        <span className="fl-dot" aria-hidden="true" />
      </div>

      <Btn
        icon={st.paused ? "play" : "pause"}
        label={st.paused ? "Resume capture" : "Pause capture"}
        disabled={!active && !st.paused}
        onClick={() => run("set_capture_paused", { paused: !st.paused })}
      />
      <Btn
        icon="stop"
        label="Stop all capture"
        danger
        disabled={!active && !st.paused}
        onClick={() => run("stop_all_capture")}
      />
      <Btn
        icon="screen"
        label={st.screen ? "Stop screen capture" : "Start screen capture"}
        on={st.screen}
        disabled={busy === "screen"}
        onClick={() => flip("screen")}
      />
      <Btn
        icon="audio"
        label={
          busy === "audio"
            ? "Starting audio…"
            : st.audio
              ? "Stop audio capture"
              : "Start audio capture"
        }
        on={st.audio}
        disabled={busy === "audio"}
        onClick={() => flip("audio")}
      />
      <Btn
        icon="open"
        label="Open Nery"
        onClick={() => run("open_main_window")}
      />
      <Btn
        icon="min"
        label="Minimize to a small button"
        onClick={() => setExp(false)}
      />
      <Btn
        icon="hide"
        label="Hide completely (bring it back from the tray menu or Ctrl/Cmd+Alt+F)"
        onClick={() => {
          hovering.current = false;
          run("set_float_enabled", { enabled: false });
        }}
      />
    </div>
  );
}

function Root() {
  const label = getCurrentWindow().label;
  if (label === "tray") return <TrayPanel />;
  if (label === "float") return <FloatPanel />;
  return <App />;
}

function App() {
  const [folderPath, setFolderPath] = useState("");
  const [screenshots, setScreenshots] = useState<Screenshot[]>([]);
  const [loading, setLoading] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const [error, setError] = useState("");
  const [aiReady, setAiReady] = useState<boolean | null>(null);
  const [modelProgress, setModelProgress] = useState<ModelProgress | null>(
    null,
  );
  const [modelError, setModelError] = useState("");
  const [scanProgress, setScanProgress] = useState("");
  const requestId = useRef(0);
  const [viewMode, setViewMode] = useState<"gallery" | "timeline">("gallery");
  const [filter, setFilter] = useState<Filter>(() => {
    try {
      const v = localStorage.getItem("nery.filter");
      return v === "screen" || v === "audio" ? v : "all";
    } catch {
      return "all";
    }
  });
  const filterRef = useRef<Filter>(filter);
  filterRef.current = filter;
  const prevFilter = useRef<Filter>(filter);
  const changeFilter = (f: Filter) => {
    setFilter(f);
    try {
      localStorage.setItem("nery.filter", f);
    } catch {
      /* storage unavailable, the filter just won't persist */
    }
  };
  const [floatOn, setFloatOn] = useState(true);

  const [license, setLicense] = useState<LicenseStatus | null>(null);
  const [paywallOpen, setPaywallOpen] = useState(false);
  const [licenseKey, setLicenseKey] = useState("");
  const [licenseBusy, setLicenseBusy] = useState<
    "activate" | "verify" | "deactivate" | null
  >(null);
  const [licenseErr, setLicenseErr] = useState("");
  const [confirmDeactivate, setConfirmDeactivate] = useState(false);
  const prevLicenseState = useRef<string | null>(null);
  const licenseRef = useRef<LicenseStatus | null>(null);
  licenseRef.current = license;
  const locked = license?.state === "expired";

  const applyLicense = (s: LicenseStatus) => {
    const prev = prevLicenseState.current;
    prevLicenseState.current = s.state;
    setLicense(s);
    if (s.state === "expired" && prev !== "expired") {
      setPaywallOpen(true);
      if (prev)
        flash(
          s.unverified
            ? "License could not be verified. Capture has been stopped."
            : "Your free trial has ended. Capture has been stopped.",
        );
    }
    if (s.state === "trial" && prev === null) {
      let seen = false;
      try {
        seen = localStorage.getItem("nery.welcomed") === "1";
        localStorage.setItem("nery.welcomed", "1");
      } catch {
        seen = true;
      }
      if (!seen) setPaywallOpen(true);
    }
  };

  useEffect(() => {
    invoke<LicenseStatus>("get_license_status")
      .then(applyLicense)
      .catch(() => {});
    const un = listen<LicenseStatus>("license-status", (e) =>
      applyLicense(e.payload),
    );
    return () => {
      un.then((fn) => fn());
    };
  }, []);

  useEffect(() => {
    if (!paywallOpen) return;
    const onKey = (e: KeyboardEvent) =>
      e.key === "Escape" && setPaywallOpen(false);
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [paywallOpen]);

  const buyNow = () =>
    invoke("open_checkout").catch((e) => setLicenseErr(cleanErr(e)));

  const activateKey = async () => {
    const k = licenseKey.trim();
    if (!k) return;
    setLicenseBusy("activate");
    setLicenseErr("");
    try {
      applyLicense(await invoke<LicenseStatus>("activate_license", { key: k }));
      setLicenseKey("");
      setPaywallOpen(false);
      flash("Nery is unlocked. Thank you for your purchase!");
    } catch (e) {
      setLicenseErr(cleanErr(e));
    } finally {
      setLicenseBusy(null);
    }
  };

  const verifyNow = async () => {
    setLicenseBusy("verify");
    setLicenseErr("");
    try {
      const s = await invoke<LicenseStatus>("verify_license");
      applyLicense(s);
      if (s.state !== "expired") {
        setPaywallOpen(false);
        flash("License verified");
      } else {
        setLicenseErr("This license is no longer valid.");
      }
    } catch (e) {
      setLicenseErr(cleanErr(e));
    } finally {
      setLicenseBusy(null);
    }
  };

  const deactivateKey = async () => {
    setConfirmDeactivate(false);
    setLicenseBusy("deactivate");
    setLicenseErr("");
    try {
      applyLicense(await invoke<LicenseStatus>("deactivate_license"));
      flash("This PC was deactivated. Your key is free to use elsewhere.");
    } catch (e) {
      setLicenseErr(cleanErr(e));
    } finally {
      setLicenseBusy(null);
    }
  };

  const [emptyCount, setEmptyCount] = useState(0);
  const [deepProgress, setDeepProgress] = useState<{
    done: number;
    total: number;
  } | null>(null);
  const [confirmDeepIndex, setConfirmDeepIndex] = useState(false);
  const [autoDescribe, setAutoDescribe] = useState(false);

  const [aiSearch, setAiSearch] = useState<{
    query: string;
    done: number;
    total: number;
  } | null>(null);
  const [nlTopic, setNlTopic] = useState("");
  const queryRef = useRef("");
  queryRef.current = searchQuery;

  const handleSelectFolder = async () => {
    try {
      const selected = await open({
        directory: true,
        multiple: false,
        title: "Select Screenshots Folder",
      });
      if (selected) {
        setFolderPath(selected as string);
      }
    } catch (err) {
      console.error("Failed to open folder picker:", err);
    }
  };

  const [expandedItems, setExpandedItems] = useState<Set<string>>(new Set());

  const toggleExpand = (key: string) =>
    setExpandedItems((prev) => {
      const next = new Set(prev);
      next.has(key) ? next.delete(key) : next.add(key);
      return next;
    });

  const [viewerId, setViewerId] = useState<number | null>(null);
  const [view, setView] = useState({ s: 1, x: 0, y: 0 });
  const [dragging, setDragging] = useState(false);
  const stageRef = useRef<HTMLDivElement>(null);
  const imgRef = useRef<HTMLImageElement>(null);
  const dragRef = useRef<{
    px: number;
    py: number;
    vx: number;
    vy: number;
    moved: boolean;
    onImg: boolean;
  } | null>(null);
  const [infoOpen, setInfoOpen] = useState(false);
  const [info, setInfo] = useState<ShotInfo | null>(null);
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState("");
  const [savingEdit, setSavingEdit] = useState(false);
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [toast, setToast] = useState("");
  const toastTimer = useRef<number | undefined>(undefined);
  const flash = (msg: string) => {
    setToast(msg);
    window.clearTimeout(toastTimer.current);
    toastTimer.current = window.setTimeout(() => setToast(""), 3500);
  };

  const filtered = useMemo(
    () =>
      screenshots.filter((s) =>
        filter === "all"
          ? true
          : filter === "audio"
            ? isAudioHit(s)
            : !isAudioHit(s),
      ),
    [screenshots, filter],
  );
  const counts = useMemo(() => {
    const audio = screenshots.filter(isAudioHit).length;
    return {
      all: screenshots.length,
      screen: screenshots.length - audio,
      audio,
    };
  }, [screenshots]);
  const sortedShots = useMemo(
    () => filtered.slice().sort((a, b) => b.created_at - a.created_at),
    [filtered],
  );
  const visible = (viewMode === "timeline" ? sortedShots : filtered).filter(
    (s) => !isAudioHit(s),
  );
  const viewerIndex =
    viewerId === null ? -1 : visible.findIndex((s) => s.id === viewerId);
  const viewerShot = viewerIndex >= 0 ? visible[viewerIndex] : null;

  const openViewer = (id: number) => setViewerId(id);
  const closeViewer = () => setViewerId(null);
  const stepViewer = (dir: 1 | -1) => {
    const next = visible[viewerIndex + dir];
    if (next) setViewerId(next.id);
  };
  const clampView = (s: number, x: number, y: number) => {
    const stage = stageRef.current;
    const img = imgRef.current;
    if (!stage || !img || s <= 1) return { s: 1, x: 0, y: 0 };
    const mx = Math.max(0, (img.offsetWidth * s - stage.clientWidth) / 2);
    const my = Math.max(0, (img.offsetHeight * s - stage.clientHeight) / 2);
    return {
      s,
      x: Math.min(mx, Math.max(-mx, x)),
      y: Math.min(my, Math.max(-my, y)),
    };
  };

  const zoomAt = (cx: number, cy: number, next: (s: number) => number) => {
    const stage = stageRef.current;
    if (!stage) return;
    const r = stage.getBoundingClientRect();
    const px = cx - (r.left + r.width / 2);
    const py = cy - (r.top + r.height / 2);
    setView((v) => {
      const s = Math.min(MAX_ZOOM, Math.max(1, next(v.s)));
      const k = s / v.s;
      return clampView(s, px - (px - v.x) * k, py - (py - v.y) * k);
    });
  };

  const zoomToggle = () => {
    const r = stageRef.current?.getBoundingClientRect();
    if (r)
      zoomAt(r.left + r.width / 2, r.top + r.height / 2, (s) =>
        s > 1 ? 1 : CLICK_ZOOM,
      );
  };

  const onStageDown = (e: ReactPointerEvent<HTMLDivElement>) => {
    if (e.button !== 0) return;
    dragRef.current = {
      px: e.clientX,
      py: e.clientY,
      vx: view.x,
      vy: view.y,
      moved: false,
      onImg: (e.target as HTMLElement).tagName === "IMG",
    };
    e.currentTarget.setPointerCapture(e.pointerId);
  };
  const onStageMove = (e: ReactPointerEvent<HTMLDivElement>) => {
    const d = dragRef.current;
    if (!d) return;
    const dx = e.clientX - d.px;
    const dy = e.clientY - d.py;
    if (!d.moved && Math.hypot(dx, dy) < 4) return;
    d.moved = true;
    if (view.s > 1) {
      setDragging(true);
      setView(clampView(view.s, d.vx + dx, d.vy + dy));
    }
  };
  const onStageUp = (e: ReactPointerEvent<HTMLDivElement>) => {
    const d = dragRef.current;
    dragRef.current = null;
    setDragging(false);
    if (!d || d.moved) return;
    if (d.onImg) zoomAt(e.clientX, e.clientY, (s) => (s > 1 ? 1 : CLICK_ZOOM));
    else if (view.s === 1) closeViewer();
  };

  const descText = info?.text ?? viewerShot?.extracted_text ?? "";

  const stampOf = (sec: number) =>
    `${fmtDay(sec)}_${new Date(sec * 1000).toTimeString().slice(0, 8).replace(/:/g, "-")}`;

  const saveCopy = async (
    defaultName: string,
    cmd: string,
    args: Record<string, unknown>,
  ) => {
    try {
      const ext = defaultName.includes(".")
        ? defaultName.split(".").pop()!
        : "";
      const dest = await save({
        defaultPath: defaultName,
        filters: ext
          ? [{ name: ext.toUpperCase(), extensions: [ext] }]
          : undefined,
      });
      if (!dest) return;
      await invoke(cmd, { ...args, dest });
      flash(`Saved to ${dest}`);
    } catch (err) {
      flash(`Download failed: ${String(err)}`);
    }
  };

  const downloadShot = () =>
    viewerShot &&
    saveCopy(viewerShot.filename, "export_screenshot", { id: viewerShot.id });

  const startEdit = () => {
    setDraft(descText);
    setInfoOpen(true);
    setEditing(true);
  };

  const saveEdit = async () => {
    if (!viewerShot) return;
    const id = viewerShot.id;
    const text = draft.trim();
    setSavingEdit(true);
    try {
      await invoke("update_screenshot_text", { id, text });
      setScreenshots((prev) =>
        prev.map((s) =>
          !isAudioHit(s) && s.id === id ? { ...s, extracted_text: text } : s,
        ),
      );
      setInfo(await invoke<ShotInfo>("get_screenshot_info", { id }));
      setEditing(false);
      flash("Description saved");
    } catch (err) {
      flash(`Could not save: ${String(err)}`);
    } finally {
      setSavingEdit(false);
    }
  };

  const deleteShot = async () => {
    if (!viewerShot) return;
    const id = viewerShot.id;
    const next = visible[viewerIndex + 1] ?? visible[viewerIndex - 1] ?? null;
    setConfirmDelete(false);
    try {
      await invoke<boolean>("delete_screenshot", { id });
      setScreenshots((prev) =>
        prev.filter((s) => isAudioHit(s) || s.id !== id),
      );
      setViewerId(next ? next.id : null);
      flash("Deleted");
    } catch (err) {
      flash(`Delete failed: ${String(err)}`);
    }
  };

  useEffect(() => {
    setView({ s: 1, x: 0, y: 0 });
    setEditing(false);
    setConfirmDelete(false);
    if (viewerId === null) {
      setInfo(null);
      return;
    }
    let stale = false;
    invoke<ShotInfo>("get_screenshot_info", { id: viewerId })
      .then((i) => !stale && setInfo(i))
      .catch(() => !stale && setInfo(null));
    return () => {
      stale = true;
    };
  }, [viewerId]);

  const [isCapturing, setIsCapturing] = useState(false);

  const [settingsOpen, setSettingsOpen] = useState(false);
  const [retentionDays, setRetentionDays] = useState(30);
  const [stats, setStats] = useState<StorageStats | null>(null);
  const [purgeDays, setPurgeDays] = useState(30);
  const [confirmPurge, setConfirmPurge] = useState(false);
  const [purging, setPurging] = useState(false);
  const [purgeMsg, setPurgeMsg] = useState("");

  const openSettings = async () => {
    setSettingsOpen(true);
    setPurgeMsg("");
    setConfirmPurge(false);
    try {
      setAutoDescribe(await invoke<boolean>("get_auto_describe"));
      setRetentionDays(await invoke<number>("get_retention_days"));
      setFloatOn(await invoke<boolean>("get_float_enabled"));
      const as = await invoke<{
        source: "mic" | "system";
        save: boolean;
        model: "fast" | "balanced" | "best";
        language: string;
      }>("get_audio_settings");
      setAudioSource(as.source);
      setSaveAudio(as.save);
      setSpeechModel(as.model);
      setSpeechLang(as.language);
      setStats(await invoke<StorageStats>("get_storage_stats"));
    } catch (err) {
      console.error("Failed to load settings:", err);
    }
  };

  const changeAutoDescribe = async (enabled: boolean) => {
    setAutoDescribe(enabled);
    try {
      await invoke("set_auto_describe", { enabled });
    } catch (err) {
      setError(`Could not save setting: ${String(err)}`);
    }
  };

  const changeFloat = async (enabled: boolean) => {
    setFloatOn(enabled);
    try {
      await invoke("set_float_enabled", { enabled });
    } catch (err) {
      setFloatOn(!enabled);
      setError(`Could not save setting: ${String(err)}`);
    }
  };

  const changeRetention = async (days: number) => {
    setRetentionDays(days);
    try {
      await invoke("set_retention_days", { days });
    } catch (err) {
      setError(`Could not save setting: ${String(err)}`);
    }
  };

  const changeAudioSettings = async (
    source: "mic" | "system",
    save: boolean,
    model: "fast" | "balanced" | "best" = speechModel,
    language: string = speechLang,
  ) => {
    setAudioSource(source);
    setSaveAudio(save);
    setSpeechModel(model);
    setSpeechLang(language);
    try {
      await invoke("set_audio_settings", { source, save, model, language });
    } catch (err) {
      setError(`Could not save setting: ${String(err)}`);
    }
  };

  const runPurge = async () => {
    setConfirmPurge(false);
    setPurging(true);
    try {
      const n = await invoke<number>("purge_captures", { days: purgeDays });
      setPurgeMsg(`Deleted ${n} capture${n === 1 ? "" : "s"}.`);
      setStats(await invoke<StorageStats>("get_storage_stats"));
      handleSearch(queryRef.current);
    } catch (err) {
      setPurgeMsg(`Purge failed: ${String(err)}`);
    } finally {
      setPurging(false);
    }
  };

  const searchRef = useRef<HTMLInputElement>(null);
  const [audioOn, setAudioOn] = useState(false);
  const [audioView, setAudioView] = useState<Screenshot | null>(null);
  const [audioEditing, setAudioEditing] = useState(false);
  const [audioDraft, setAudioDraft] = useState("");
  const [audioSaving, setAudioSaving] = useState(false);
  const [audioConfirm, setAudioConfirm] = useState(false);
  const [audioSource, setAudioSource] = useState<"mic" | "system">("mic");
  const [saveAudio, setSaveAudio] = useState(false);
  const [speechModel, setSpeechModel] = useState<"fast" | "balanced" | "best">(
    "balanced",
  );
  const [speechLang, setSpeechLang] = useState("auto");
  const [audioBusy, setAudioBusy] = useState(false);
  const [audioModel, setAudioModel] = useState<{
    completed: number;
    total: number;
  } | null>(null);
  const [privacy, setPrivacy] = useState<{
    paused: boolean;
    reason: string | null;
  }>({
    paused: false,
    reason: null,
  });
  const [monitorCount, setMonitorCount] = useState(1);
  const [captureMonitors, setCaptureMonitors] = useState<number[]>([0]);
  const [privacyApps, setPrivacyApps] = useState("");

  useEffect(() => {
    invoke<boolean>("is_audio_capturing")
      .then(setAudioOn)
      .catch(() => {});
    invoke<{ paused: boolean; reason: string | null }>("get_privacy_status")
      .then(setPrivacy)
      .catch(() => {});
    invoke<number>("monitor_count")
      .then(setMonitorCount)
      .catch(() => {});
    invoke<number[]>("get_capture_monitors")
      .then(setCaptureMonitors)
      .catch(() => {});
    invoke<string[]>("get_privacy_apps")
      .then((apps) => setPrivacyApps(apps.join("\n")))
      .catch(() => {});
  }, []);

  const startAudioEdit = () => {
    if (!audioView) return;
    setAudioDraft(audioView.extracted_text);
    setAudioEditing(true);
  };

  const saveAudioEdit = async () => {
    if (!audioView) return;
    const id = audioView.id;
    const text = audioDraft.trim();
    if (!text) {
      flash("A transcript can't be empty. Delete it instead.");
      return;
    }
    setAudioSaving(true);
    try {
      await invoke("update_transcript", { id, text });
      setScreenshots((prev) =>
        prev.map((s) =>
          isAudioHit(s) && s.id === id ? { ...s, extracted_text: text } : s,
        ),
      );
      setAudioView({ ...audioView, extracted_text: text });
      setAudioEditing(false);
      flash("Transcript saved");
    } catch (err) {
      flash(`Could not save: ${String(err)}`);
    } finally {
      setAudioSaving(false);
    }
  };

  const deleteAudio = async () => {
    if (!audioView) return;
    const id = audioView.id;
    setAudioConfirm(false);
    try {
      await invoke("delete_transcript", { id });
      setScreenshots((prev) =>
        prev.filter((s) => !(isAudioHit(s) && s.id === id)),
      );
      setAudioView(null);
      flash("Transcript deleted");
    } catch (err) {
      flash(`Delete failed: ${String(err)}`);
    }
  };

  const downloadAudioClip = () =>
    audioView &&
    saveCopy(
      `nery-audio-${stampOf(audioView.created_at)}.wav`,
      "export_audio_clip",
      {
        id: audioView.id,
      },
    );

  const downloadTranscript = () =>
    audioView &&
    saveCopy(
      `nery-transcript-${stampOf(audioView.created_at)}.txt`,
      "export_transcript",
      {
        id: audioView.id,
      },
    );

  const toggleAudio = async () => {
    const next = !audioOn;
    setAudioBusy(true);
    try {
      await invoke("toggle_audio_capture", { start: next });
      setAudioOn(next);
    } catch (err) {
      if (isLicenseErr(err)) setPaywallOpen(true);
      else setError(`Audio capture: ${String(err)}`);
    } finally {
      setAudioBusy(false);
      setAudioModel(null);
    }
  };

  const toggleCapture = async () => {
    const next = !isCapturing;
    try {
      await invoke("toggle_capture", { start: next });
      setIsCapturing(next);
      if (next) {
        setScreenshots(
          await invoke<Screenshot[]>("search_all", {
            query: queryRef.current.trim(),
          }),
        );
      }
    } catch (err) {
      if (isLicenseErr(err)) setPaywallOpen(true);
      else setError(`Capture: ${String(err)}`);
    }
  };

  const toggleMonitor = async (i: number) => {
    const next = captureMonitors.includes(i)
      ? captureMonitors.filter((x) => x !== i)
      : [...captureMonitors, i].sort();
    if (next.length === 0) return;
    setCaptureMonitors(next);
    try {
      await invoke("set_capture_monitors", { indices: next });
    } catch (err) {
      setError(`Could not save setting: ${String(err)}`);
    }
  };

  const savePrivacyApps = async () => {
    const apps = privacyApps
      .split("\n")
      .map((l) => l.trim())
      .filter(Boolean);
    try {
      await invoke("set_privacy_apps", { apps });
    } catch (err) {
      setError(`Could not save setting: ${String(err)}`);
    }
  };

  useEffect(() => {
    setAudioEditing(false);
    setAudioConfirm(false);
  }, [audioView?.id]);

  useEffect(() => {
    if (!audioView) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      if (audioEditing) setAudioEditing(false);
      else if (audioConfirm) setAudioConfirm(false);
      else setAudioView(null);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [audioView, audioEditing, audioConfirm]);

  useEffect(() => {
    if (!settingsOpen) return;
    const onKey = (e: KeyboardEvent) =>
      e.key === "Escape" && setSettingsOpen(false);
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [settingsOpen]);

  useEffect(() => {
    invoke<boolean>("is_capturing").then(setIsCapturing);
  }, []);

  useEffect(() => {
    if (viewerId !== null && viewerIndex === -1) setViewerId(null);
  }, [viewerId, viewerIndex]);

  useEffect(() => {
    if (!viewerShot) return;

    const onKey = (e: KeyboardEvent) => {
      if ((e.target as HTMLElement)?.tagName === "TEXTAREA") {
        if (e.key === "Escape") setEditing(false);
        return;
      }
      if (e.key === "Escape") {
        if (confirmDelete) setConfirmDelete(false);
        else closeViewer();
      } else if (e.key === "ArrowRight") stepViewer(1);
      else if (e.key === "ArrowLeft") stepViewer(-1);
    };
    window.addEventListener("keydown", onKey);

    const prevOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";

    [visible[viewerIndex - 1], visible[viewerIndex + 1]].forEach((n) => {
      if (n) new Image().src = convertFileSrc(n.path);
    });

    return () => {
      window.removeEventListener("keydown", onKey);
      document.body.style.overflow = prevOverflow;
    };
  }, [viewerId, viewerIndex, visible]);

  useEffect(() => {
    const unlisteners: Array<() => void> = [];
    let disposed = false;

    const add = (p: Promise<() => void>) =>
      p.then((fn) => (disposed ? fn() : unlisteners.push(fn)));

    add(
      listen<{ current: number; total: number; filename: string }>(
        "scan-progress",
        (e) => {
          const { current, total, filename } = e.payload;
          setScanProgress(`Analyzing ${current}/${total} — ${filename}`);
        },
      ),
    );
    add(listen("scan-finished", () => setScanProgress("")));
    add(
      listen<{ screen: boolean; audio: boolean }>("capture-state", (e) => {
        setIsCapturing(e.payload.screen);
        setAudioOn(e.payload.audio);
      }),
    );
    add(
      listen<{ paused: boolean; reason: string | null }>(
        "privacy-status",
        (e) => setPrivacy(e.payload),
      ),
    );
    add(
      listen<{ completed: number; total: number }>(
        "audio-model-progress",
        (e) => setAudioModel(e.payload),
      ),
    );
    add(
      listen<string>("audio-error", (e) => {
        setError(`Audio: ${String(e.payload)}`);
        setAudioOn(false);
      }),
    );
    add(listen<string>("audio-warning", (e) => flash(String(e.payload))));
    add(
      listen<{ done: number; total: number }>("deep-progress", (e) =>
        setDeepProgress(e.payload),
      ),
    );

    // Model download
    add(
      listen<ModelProgress>("model-progress", (e) => {
        setModelError("");
        setModelProgress(e.payload);
      }),
    );
    add(
      listen("model-ready", () => {
        setAiReady(true);
        setModelProgress(null);
        setModelError("");
      }),
    );
    add(
      listen<string>("model-error", (e) => {
        setModelError(String(e.payload));
        setModelProgress(null);
      }),
    );

    add(
      listen<{ searchId: number; done: number; total: number }>(
        "ai-search-progress",
        (e) => {
          if (e.payload.searchId !== requestId.current) return;
          setAiSearch((p) =>
            p ? { ...p, done: e.payload.done, total: e.payload.total } : p,
          );
        },
      ),
    );
    add(
      listen<{ searchId: number; shot: Screenshot }>("ai-search-match", (e) => {
        if (e.payload.searchId !== requestId.current) return;
        setScreenshots((prev) =>
          prev.some((s) => keyOf(s) === keyOf(e.payload.shot))
            ? prev
            : [...prev, e.payload.shot],
        );
      }),
    );
    add(
      listen("focus-search", () => {
        searchRef.current?.focus();
        searchRef.current?.select();
      }),
    );

    return () => {
      disposed = true;
      unlisteners.forEach((fn) => fn());
    };
  }, []);

  useEffect(() => {
    if (screenshots.length === 0) {
      setEmptyCount(0);
      return;
    }
    invoke<number>("count_empty")
      .then(setEmptyCount)
      .catch(() => setEmptyCount(0));
  }, [screenshots]);

  useEffect(() => {
    const checkOllama = async () => {
      try {
        const names = await invoke<string[]>("list_models");
        const hasModel = [MODEL, EMBED_MODEL].every((n) =>
          names.some((x) => x.startsWith(n)),
        );
        setAiReady(hasModel);
        if (hasModel) {
          setModelProgress(null);
          setModelError("");
        }
      } catch {
        setAiReady(false);
      }
    };

    checkOllama();
    const interval = setInterval(checkOllama, 3000);
    return () => clearInterval(interval);
  }, []);

  useEffect(() => {
    if (!isCapturing && !audioOn) return;
    const t = setInterval(
      async () => {
        const r = await invoke<Screenshot[]>("search_all", {
          query: queryRef.current.trim(),
        });
        setScreenshots(r);
      },
      audioOn ? 3000 : 10000,
    );
    return () => clearInterval(t);
  }, [isCapturing, audioOn]);

  const handleSearch = async (query: string) => {
    const q = query.trim();
    const myId = ++requestId.current;
    invoke("cancel_ai_search").catch(() => {});
    setAiSearch(null);
    setNlTopic("");
    setError("");

    try {
      const wordCount = q === "" ? 0 : q.split(/\s+/).length;

      let results = await invoke<Screenshot[]>("search_all", { query: q });
      if (myId !== requestId.current) return;
      setScreenshots(results);

      // Voice-only view: the screenshot-specific searches below are wasted work.
      if (filterRef.current === "audio") return;

      let topic = q;
      if (wordCount > 1) {
        try {
          const nl = await invoke<{ topic: string; shots: Screenshot[] }>(
            "natural_search",
            { query: q },
          );
          if (myId !== requestId.current) return;
          topic = nl.topic || q;
          const seen = new Set(screenIds(results));
          const extra = nl.shots.filter((s) => !seen.has(s.id));
          if (extra.length > 0) {
            results = [...results, ...extra];
            setScreenshots(results);
            setNlTopic(topic);
          }
        } catch (err) {
          console.warn("Described search unavailable, using text only:", err);
        }
      }

      const topicWords = topic.split(/\s+/).filter(Boolean).length;
      if (
        q === "" ||
        screenIds(results).length >= 5 ||
        !aiReady ||
        licenseRef.current?.state === "expired" ||
        topicWords > 3
      )
        return;

      setAiSearch({ query: topic, done: 0, total: 0 });
      await invoke("lazy_ai_search", {
        query: topic,
        existingIds: screenIds(results),
        searchId: myId,
      });
    } catch (err) {
      if (myId !== requestId.current) return;
      console.error("Search failed:", err);
      setError("Search failed. Try again.");
    } finally {
      if (myId === requestId.current) setAiSearch(null);
    }
  };

  useEffect(() => {
    if (searchQuery.trim() === "") {
      handleSearch("");
      return;
    }
    const t = setTimeout(() => handleSearch(searchQuery), 400);
    return () => clearTimeout(t);
  }, [searchQuery, aiReady]);

  useEffect(() => {
    const sync = () =>
      invoke<boolean>("get_float_enabled")
        .then(setFloatOn)
        .catch(() => {});
    sync();
    window.addEventListener("focus", sync);
    return () => window.removeEventListener("focus", sync);
  }, []);

  useEffect(() => {
    if (filter === "audio") {
      invoke("cancel_ai_search").catch(() => {});
      setAiSearch(null);
    } else if (prevFilter.current === "audio") {
      handleSearch(queryRef.current);
    }
    prevFilter.current = filter;
  }, [filter]);

  const handleScan = async () => {
    if (!folderPath) return;
    setLoading(true);
    setError("");
    try {
      const result = await invoke<Screenshot[]>("scan_folder", { folderPath });
      setScreenshots(result);
    } catch (err) {
      console.error("Failed to scan folder:", err);
      if (isLicenseErr(err)) setPaywallOpen(true);
      else setError(`Scan failed: ${String(err)}`);
    } finally {
      setLoading(false);
    }
  };

  const status = () => {
    if (error) return error;
    if (audioModel && audioModel.total > 0)
      return `Downloading speech model… ${Math.round((audioModel.completed / audioModel.total) * 100)}%`;
    if (aiSearch)
      return `Nery is searching for "${aiSearch.query}" for you…${
        aiSearch.total > 0 ? ` (${aiSearch.done}/${aiSearch.total})` : ""
      }`;
    if (scanProgress) return scanProgress;
    if (loading) return "Scanning folder…";
    if (screenshots.length > 0) {
      const n = filtered.length;
      if (n === 0)
        return filter === "audio"
          ? "No voice transcripts in these results."
          : "No screen captures in these results.";
      if (filter === "audio")
        return `${n} voice transcript${n === 1 ? "" : "s"}`;
      return `${n} result${n === 1 ? "" : "s"}${nlTopic ? ` · best guesses for “${nlTopic}”` : ""}`;
    }
    if (searchQuery.trim() !== "") return `No results match "${searchQuery}".`;
    return "Choose a folder and scan to index your screenshots.";
  };

  const modelPct =
    modelProgress && modelProgress.total > 0
      ? Math.min(
          100,
          Math.round((modelProgress.completed / modelProgress.total) * 100),
        )
      : null;

  const deepPct =
    deepProgress && deepProgress.total > 0
      ? Math.max(0, Math.round((deepProgress.done / deepProgress.total) * 100))
      : 0;
  const deepStopping = !!deepProgress && deepProgress.done < 0;

  return (
    <>
      <header className="topbar">
        <div className="topbar-inner">
          <div className="brand">
            <h1 aria-label="Nery">
              <svg
                className="brand-mark"
                viewBox="112 112 288 288"
                aria-hidden="true"
              >
                <defs>
                  <linearGradient
                    id="brand-n"
                    gradientUnits="userSpaceOnUse"
                    x1="112"
                    y1="150"
                    x2="400"
                    y2="362"
                  >
                    <stop offset="0" stopColor="#ff2e93" />
                    <stop offset="0.52" stopColor="#7c4dff" />
                    <stop offset="1" stopColor="#22e4ff" />
                  </linearGradient>
                </defs>
                <g fill="url(#brand-n)">
                  <rect x="112" y="112" width="76" height="288" />
                  <polygon points="200,112 312,274.4 312,400 200,237.6" />
                  <polygon points="324,112 400,112 400,324 324,400" />
                </g>
              </svg>
              <span className="brand-word" aria-hidden="true">
                ery
              </span>
            </h1>
            <p>Your offline memory assistant</p>
          </div>

          <label className="field">
            <svg viewBox="0 0 24 24" aria-hidden="true">
              <circle cx="11" cy="11" r="7" />
              <path d="M20 20l-3.5-3.5" />
            </svg>
            <input
              type="text"
              placeholder="Search, or describe it: an article about solar panels"
              value={searchQuery}
              onChange={(e) => setSearchQuery(e.target.value)}
              aria-label="Search screenshots"
              ref={searchRef}
            />
          </label>

          <div className="topbar-right">
            <div className="folder">
              <button
                className="folder-select-btn"
                onClick={handleSelectFolder}
                title="Select folder"
                aria-label="Select folder"
              >
                <svg viewBox="0 0 24 24" aria-hidden="true">
                  <path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z" />
                </svg>
              </button>
              <input
                type="text"
                placeholder="C:\Users\Username\Pictures\Screenshots"
                value={folderPath}
                onChange={(e) => setFolderPath(e.target.value)}
                onKeyDown={(e) => e.key === "Enter" && handleScan()}
                aria-label="Screenshots folder path"
              />
              <button
                className="scan-btn"
                onClick={handleScan}
                disabled={loading}
              >
                {loading ? "Scanning…" : "Scan folder"}
              </button>
              <button
                className={`capture-toggle ${isCapturing ? "active" : ""}`}
                onClick={toggleCapture}
              >
                {isCapturing ? "● Capturing" : "Start Capture"}
              </button>
              <button
                className={`capture-toggle ${audioOn ? "active" : ""}`}
                onClick={toggleAudio}
                disabled={audioBusy}
                title="Transcribe microphone audio locally"
              >
                <svg viewBox="0 0 24 24" aria-hidden="true">
                  <rect x="9" y="3" width="6" height="11" rx="3" />
                  <path d="M5 11a7 7 0 0 0 14 0M12 18v3" />
                </svg>
                {audioBusy
                  ? "Starting…"
                  : audioOn
                    ? "● Listening"
                    : "Audio Capture"}
              </button>
            </div>
            <button
              type="button"
              className={`icon-btn${floatOn ? " on" : ""}`}
              onClick={() => changeFloat(!floatOn)}
              title={
                floatOn
                  ? "Hide the floating control button"
                  : "Show the floating control button"
              }
              aria-label="Toggle floating control button"
              aria-pressed={floatOn}
            >
              <svg viewBox="0 0 24 24" aria-hidden="true">
                <circle cx="12" cy="12" r="9" />
                <circle cx="12" cy="12" r="3" />
              </svg>
            </button>
            <button
              type="button"
              className="icon-btn"
              onClick={openSettings}
              title="Settings"
              aria-label="Settings"
            >
              <svg viewBox="0 0 24 24" aria-hidden="true">
                <circle cx="12" cy="12" r="3" />
                <path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33h0a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51h0a1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82v0a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z" />
              </svg>
            </button>
          </div>
        </div>
      </header>

      <main className="content">
        {license && license.state !== "licensed" && (
          <div
            className={`license-banner${locked ? " expired" : ""}`}
            role="status"
          >
            <span className="privacy-dot" aria-hidden="true" />
            <span>
              {locked
                ? license.unverified
                  ? "Your license could not be verified. Capture, scanning and AI search are paused."
                  : `Your ${license.trial_days}-day free trial has ended. Capture, scanning and AI search are paused. Your existing captures are still yours.`
                : `Free trial: ${fmtLeft(license.secs_left)} left (ends ${fmtWhen(license.trial_ends_at)}). Buy once for ${license.price}, no subscription.`}
            </span>
            <button
              type="button"
              className="deep-cancel-btn"
              onClick={() => setPaywallOpen(true)}
            >
              {locked ? `Unlock · ${license.price}` : "Buy or enter key"}
            </button>
          </div>
        )}
        {license?.state === "licensed" && license.grace_days_left !== null && (
          <div className="license-banner expired" role="alert">
            <span className="privacy-dot" aria-hidden="true" />
            <span>
              {`Nery could not re-check your license. Connect to the internet within ${license.grace_days_left} day${license.grace_days_left === 1 ? "" : "s"} to keep it active.`}
            </span>
            <button
              type="button"
              className="deep-cancel-btn"
              disabled={licenseBusy === "verify"}
              onClick={verifyNow}
            >
              {licenseBusy === "verify" ? "Checking…" : "Verify now"}
            </button>
          </div>
        )}
        {(privacy.paused || privacy.reason) && (
          <div className="privacy-banner" role="alert">
            <span className="privacy-dot" aria-hidden="true" />
            <span>
              {privacy.paused
                ? "Capture paused (privacy mode)"
                : `Capture paused: "${privacy.reason}" is in focus`}
            </span>
            {privacy.paused && (
              <button
                type="button"
                className="deep-cancel-btn"
                onClick={() => invoke("set_capture_paused", { paused: false })}
              >
                Resume
              </button>
            )}
          </div>
        )}
        <div className="statusbar">
          <p className={`status${error ? " error" : ""}`} role="status">
            {aiSearch && <span className="spinner" aria-hidden="true" />}
            {status()}
          </p>

          <div className="statusbar-controls">
            <div
              className="view-toggle filter-toggle"
              role="group"
              aria-label="Show"
            >
              {(
                [
                  ["all", "All"],
                  ["screen", "Screen"],
                  ["audio", "Audio"],
                ] as const
              ).map(([k, label]) => (
                <button
                  key={k}
                  type="button"
                  className={filter === k ? "active" : ""}
                  aria-pressed={filter === k}
                  onClick={() => changeFilter(k)}
                >
                  {label}
                  <span className="filter-count">{counts[k]}</span>
                </button>
              ))}
            </div>
            <div className="view-toggle" role="group" aria-label="View mode">
              <button
                type="button"
                className={viewMode === "gallery" ? "active" : ""}
                aria-pressed={viewMode === "gallery"}
                onClick={() => setViewMode("gallery")}
              >
                <svg viewBox="0 0 24 24" aria-hidden="true">
                  <rect x="3" y="3" width="7" height="7" rx="1" />
                  <rect x="14" y="3" width="7" height="7" rx="1" />
                  <rect x="3" y="14" width="7" height="7" rx="1" />
                  <rect x="14" y="14" width="7" height="7" rx="1" />
                </svg>
                Gallery
              </button>
              <button
                type="button"
                className={viewMode === "timeline" ? "active" : ""}
                aria-pressed={viewMode === "timeline"}
                onClick={() => setViewMode("timeline")}
              >
                <svg viewBox="0 0 24 24" aria-hidden="true">
                  <path d="M12 3v18" />
                  <circle cx="12" cy="7" r="2" />
                  <circle cx="12" cy="17" r="2" />
                  <path d="M16 7h5M3 17h5" />
                </svg>
                Timeline
              </button>
            </div>
          </div>
        </div>

        {/* AI model: download progress / error */}
        {aiReady === false && (
          <div className={`task${modelError ? " failed" : ""}`} role="status">
            <div className="task-inner">
              <div className="task-head">
                <span>
                  {modelError
                    ? "AI model setup failed"
                    : modelProgress
                      ? phaseLabel(modelProgress.status)
                      : "Starting local AI engine"}
                </span>
                {!modelError && modelPct !== null && (
                  <span className="task-value">{modelPct}%</span>
                )}
              </div>

              {modelError ? (
                <p className="task-meta task-meta-error">{modelError}</p>
              ) : (
                <>
                  <div className="bar">
                    <div
                      className={`bar-fill${modelPct === null ? " indeterminate" : ""}`}
                      style={
                        modelPct !== null
                          ? { width: `${modelPct}%` }
                          : undefined
                      }
                    />
                  </div>
                  <p className="task-meta">
                    {modelProgress?.model ?? MODEL}
                    {modelProgress && modelProgress.total > 0
                      ? ` · ${fmtBytes(modelProgress.completed)} of ${fmtBytes(modelProgress.total)}`
                      : ""}
                    {" · one-time download, then fully offline"}
                  </p>
                </>
              )}
            </div>
          </div>
        )}

        {/* Deep index */}
        {deepProgress ? (
          <div className="task">
            <div className="task-inner">
              <div className="task-head">
                <span>Deep indexing images</span>
                <span className="task-value">
                  {deepStopping
                    ? "Stopping…"
                    : `${deepProgress.done} / ${deepProgress.total}`}
                </span>
              </div>
              <div className="bar">
                <div className="bar-fill" style={{ width: `${deepPct}%` }} />
              </div>
              <div className="task-footer">
                <p className="task-meta">
                  {deepStopping
                    ? "Finishing the current image…"
                    : "Running AI on your CPU"}
                </p>
                <button
                  className="task-cancel-btn"
                  disabled={deepStopping}
                  onClick={async () => {
                    await invoke("cancel_deep_index");
                    setDeepProgress((prev) =>
                      prev ? { ...prev, done: -1 } : null,
                    );
                  }}
                >
                  Stop
                </button>
              </div>
            </div>
          </div>
        ) : aiReady && emptyCount > 0 ? (
          <div className="deep-index-container">
            {!confirmDeepIndex ? (
              <button
                className="deep-index-btn"
                disabled={loading}
                onClick={() => setConfirmDeepIndex(true)}
              >
                Deep index {emptyCount} remaining image
                {emptyCount === 1 ? "" : "s"}
              </button>
            ) : (
              <div className="deep-confirm">
                <p>Run AI on {emptyCount} images? This uses CPU.</p>
                <button
                  className="deep-index-btn"
                  onClick={async () => {
                    setConfirmDeepIndex(false);
                    setLoading(true);
                    try {
                      setDeepProgress({ done: 0, total: emptyCount });
                      await invoke("deep_index_empty");

                      const result = await invoke<Screenshot[]>(
                        "search_screenshots",
                        { query: "" },
                      );
                      setScreenshots(result);
                      setEmptyCount(0);
                    } catch (err) {
                      if (isLicenseErr(err)) setPaywallOpen(true);
                      else setError(`Deep index failed: ${String(err)}`);
                    } finally {
                      setLoading(false);
                      setDeepProgress(null);
                    }
                  }}
                >
                  Yes, start
                </button>
                <button
                  className="deep-cancel-btn"
                  onClick={() => setConfirmDeepIndex(false)}
                >
                  Cancel
                </button>
              </div>
            )}
          </div>
        ) : null}

        {viewMode === "gallery" ? (
          <section className="gallery">
            {filtered.map((shot) =>
              isAudioHit(shot) ? (
                <figure
                  className="tile clickable"
                  key={keyOf(shot)}
                  role="button"
                  tabIndex={0}
                  aria-label="Play audio and read transcript"
                  onClick={() => setAudioView(shot)}
                  onKeyDown={(e) => e.key === "Enter" && setAudioView(shot)}
                >
                  <div className="tile-inner">
                    <div className="audio-body">
                      <WaveIcon />
                      <p className="audio-text">{shot.extracted_text}</p>
                    </div>
                    <figcaption>
                      <Badges shot={shot} showMonitor={false} />
                      {fmtWhen(shot.created_at)}
                    </figcaption>
                  </div>
                </figure>
              ) : (
                <figure className="tile" key={keyOf(shot)}>
                  <div className="tile-inner">
                    <Thumb shot={shot} onOpen={() => openViewer(shot.id)} />
                    <figcaption title={shot.filename}>
                      <Badges shot={shot} showMonitor={monitorCount > 1} />
                      {shot.filename}
                    </figcaption>
                  </div>
                </figure>
              ),
            )}
          </section>
        ) : (
          <section className="timeline">
            {sortedShots.map((shot) => {
              const audio = isAudioHit(shot);
              const key = keyOf(shot);
              const date = new Date(shot.created_at * 1000);
              const timeString = date.toLocaleTimeString([], {
                hour: "2-digit",
                minute: "2-digit",
              });
              const isExpanded = expandedItems.has(key);

              return (
                <div className="timeline-item" key={key}>
                  <div className="timeline-marker">
                    <span className="timeline-time">{timeString}</span>
                    <span className="timeline-date">
                      {date.toLocaleDateString()}
                    </span>
                  </div>
                  <div className="timeline-rail" aria-hidden="true" />
                  <div className="timeline-card">
                    <div className="timeline-card-inner">
                      {audio ? (
                        <div
                          className="timeline-wave clickable"
                          role="button"
                          tabIndex={0}
                          aria-label="Play audio and read transcript"
                          onClick={() => setAudioView(shot)}
                          onKeyDown={(e) =>
                            e.key === "Enter" && setAudioView(shot)
                          }
                        >
                          <WaveIcon />
                        </div>
                      ) : (
                        <div className="timeline-thumb">
                          <Thumb
                            shot={shot}
                            onOpen={() => openViewer(shot.id)}
                          />
                        </div>
                      )}
                      <div className="timeline-info">
                        <p className="timeline-filename" title={shot.filename}>
                          <Badges shot={shot} showMonitor={monitorCount > 1} />
                          {audio ? "Audio transcript" : shot.filename}
                        </p>
                        <p
                          className={`timeline-snippet${isExpanded ? " expanded" : ""}`}
                        >
                          {shot.extracted_text || "No text found"}
                        </p>
                        {shot.extracted_text &&
                          shot.extracted_text.length > 180 && (
                            <button
                              type="button"
                              className="see-more-btn"
                              onClick={() => toggleExpand(key)}
                            >
                              {isExpanded ? "Show less" : "See more…"}
                            </button>
                          )}
                      </div>
                    </div>
                  </div>
                </div>
              );
            })}
          </section>
        )}
      </main>

      {viewerShot && (
        <div
          className={`lightbox${infoOpen ? " panel-open" : ""}`}
          role="dialog"
          aria-modal="true"
          aria-label={viewerShot.filename}
          onClick={closeViewer}
        >
          <div className="lb-bar" onClick={(e) => e.stopPropagation()}>
            <div className="lb-title">
              <span className="lb-name" title={viewerShot.filename}>
                {viewerShot.filename}
              </span>
              {viewerShot.created_at > 0 && (
                <span className="lb-date">
                  {fmtWhen(viewerShot.created_at)}
                </span>
              )}
            </div>
            <div className="lb-actions">
              <span className="lb-count">
                {view.s > 1 ? `${Math.round(view.s * 100)}% · ` : ""}
                {viewerIndex + 1} / {visible.length}
              </span>
              <button
                type="button"
                className={`lb-btn${infoOpen ? " on" : ""}`}
                onClick={() => setInfoOpen((o) => !o)}
                aria-pressed={infoOpen}
                aria-label="Show description"
                title="Description"
              >
                <Icon name="info" />
              </button>
              <button
                type="button"
                className="lb-btn"
                onClick={startEdit}
                aria-label="Edit description"
                title="Edit description"
              >
                <Icon name="edit" />
              </button>
              <button
                type="button"
                className="lb-btn"
                onClick={downloadShot}
                aria-label="Download"
                title="Download"
              >
                <Icon name="download" />
              </button>
              <button
                type="button"
                className={`lb-btn danger${confirmDelete ? " on" : ""}`}
                onClick={() => setConfirmDelete((c) => !c)}
                aria-label="Delete"
                title="Delete"
              >
                <Icon name="trash" />
              </button>
              <button
                type="button"
                className="lb-btn"
                onClick={zoomToggle}
                aria-label={view.s > 1 ? "Fit to screen" : "Zoom in"}
                title={view.s > 1 ? "Fit to screen" : "Zoom in"}
              >
                <svg viewBox="0 0 24 24" aria-hidden="true">
                  <circle cx="11" cy="11" r="7" />
                  <path d="M20 20l-3.5-3.5" />
                  {view.s > 1 ? (
                    <path d="M8 11h6" />
                  ) : (
                    <path d="M8 11h6M11 8v6" />
                  )}
                </svg>
              </button>
              <button
                type="button"
                className="lb-btn"
                onClick={closeViewer}
                aria-label="Close"
                title="Close (Esc)"
              >
                <svg viewBox="0 0 24 24" aria-hidden="true">
                  <path d="M6 6l12 12M18 6L6 18" />
                </svg>
              </button>
            </div>
          </div>

          {confirmDelete && (
            <div
              className="deep-confirm lb-confirm"
              role="alertdialog"
              onClick={(e) => e.stopPropagation()}
            >
              <p>
                {info && !info.in_captures
                  ? "Remove from Nery? The original file stays in its folder."
                  : "Delete this capture permanently?"}
              </p>
              <button
                type="button"
                className="modal-danger"
                onClick={deleteShot}
              >
                Delete
              </button>
              <button
                type="button"
                className="deep-cancel-btn"
                onClick={() => setConfirmDelete(false)}
              >
                Cancel
              </button>
            </div>
          )}

          <div
            ref={stageRef}
            className={`lb-stage${view.s > 1 ? " zoomed" : ""}${dragging ? " dragging" : ""}`}
            onPointerDown={onStageDown}
            onPointerMove={onStageMove}
            onPointerUp={onStageUp}
            onPointerCancel={() => {
              dragRef.current = null;
              setDragging(false);
            }}
            onWheel={(e) => {
              const f = Math.exp(-e.deltaY * 0.002);
              zoomAt(e.clientX, e.clientY, (s) => s * f);
            }}
            onClick={(e) => e.stopPropagation()}
          >
            <div
              className={`lb-zoom${dragging ? " dragging" : ""}`}
              style={{
                transform: `translate(${view.x}px, ${view.y}px) scale(${view.s})`,
              }}
            >
              <div className="lb-frame" key={viewerShot.id}>
                <img
                  ref={imgRef}
                  src={convertFileSrc(viewerShot.path)}
                  alt={viewerShot.filename}
                  draggable={false}
                />
              </div>
            </div>
          </div>

          {infoOpen && (
            <aside className="lb-panel" onClick={(e) => e.stopPropagation()}>
              <div className="lb-panel-head">
                <span className="modal-label">Description</span>
                {info && (
                  <span
                    className={`badge ${
                      info.source === "ocr"
                        ? "badge-screen"
                        : info.source === "ai"
                          ? "badge-ai"
                          : ""
                    }`}
                  >
                    {info.source === "ocr"
                      ? "OCR"
                      : info.source === "ai"
                        ? "AI"
                        : "NONE"}
                  </span>
                )}
              </div>

              {editing ? (
                <>
                  <textarea
                    className="modal-textarea lb-edit"
                    value={draft}
                    onChange={(e) => setDraft(e.target.value)}
                    onKeyDown={(e) => {
                      if ((e.ctrlKey || e.metaKey) && e.key === "Enter")
                        saveEdit();
                    }}
                    autoFocus
                    spellCheck={false}
                    aria-label="Edit description"
                  />
                  <div className="modal-row">
                    <button
                      type="button"
                      className="deep-index-btn"
                      disabled={savingEdit}
                      onClick={saveEdit}
                    >
                      {savingEdit ? "Saving…" : "Save"}
                    </button>
                    <button
                      type="button"
                      className="deep-cancel-btn"
                      onClick={() => setEditing(false)}
                    >
                      Cancel
                    </button>
                  </div>
                  <p className="modal-hint">
                    Ctrl+Enter saves. Search uses this text from now on.
                  </p>
                </>
              ) : (
                <>
                  <p className={`lb-desc${descText ? "" : " empty"}`}>
                    {descText ||
                      "Nothing was extracted from this image yet. Edit to write your own description."}
                  </p>
                  <button
                    type="button"
                    className="deep-cancel-btn"
                    onClick={startEdit}
                  >
                    Edit description
                  </button>
                </>
              )}

              {info && !info.in_captures && (
                <p className="modal-hint">
                  From a scanned folder. Delete only removes it from Nery.
                </p>
              )}
            </aside>
          )}

          <button
            type="button"
            className="lb-nav prev"
            disabled={viewerIndex <= 0}
            onClick={(e) => {
              e.stopPropagation();
              stepViewer(-1);
            }}
            aria-label="Previous image"
          >
            <svg viewBox="0 0 24 24" aria-hidden="true">
              <path d="M15 5l-7 7 7 7" />
            </svg>
          </button>
          <button
            type="button"
            className="lb-nav next"
            disabled={viewerIndex >= visible.length - 1}
            onClick={(e) => {
              e.stopPropagation();
              stepViewer(1);
            }}
            aria-label="Next image"
          >
            <svg viewBox="0 0 24 24" aria-hidden="true">
              <path d="M9 5l7 7-7 7" />
            </svg>
          </button>
        </div>
      )}

      {audioView && (
        <div className="modal-backdrop" onClick={() => setAudioView(null)}>
          <div
            className="modal"
            role="dialog"
            aria-modal="true"
            aria-label="Audio transcript"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="modal-inner">
              <div className="modal-head">
                <span>Audio · {fmtWhen(audioView.created_at)}</span>
                <button
                  className="lb-btn"
                  onClick={() => setAudioView(null)}
                  aria-label="Close"
                >
                  <svg viewBox="0 0 24 24" aria-hidden="true">
                    <path d="M6 6l12 12M18 6L6 18" />
                  </svg>
                </button>
              </div>
              {audioView.path ? (
                <audio
                  className="audio-player"
                  controls
                  autoPlay
                  src={convertFileSrc(audioView.path)}
                />
              ) : (
                <p className="modal-hint warn">
                  No clip was saved for this one. Turn on "Keep audio clips" in
                  Settings to play new recordings back.
                </p>
              )}

              {audioEditing ? (
                <>
                  <textarea
                    className="modal-textarea audio-edit"
                    value={audioDraft}
                    onChange={(e) => setAudioDraft(e.target.value)}
                    onKeyDown={(e) => {
                      if ((e.ctrlKey || e.metaKey) && e.key === "Enter")
                        saveAudioEdit();
                    }}
                    autoFocus
                    spellCheck={false}
                    aria-label="Edit transcript"
                  />
                  <div className="action-row">
                    <button
                      type="button"
                      className="deep-index-btn"
                      disabled={audioSaving}
                      onClick={saveAudioEdit}
                    >
                      {audioSaving ? "Saving…" : "Save"}
                    </button>
                    <button
                      type="button"
                      className="deep-cancel-btn"
                      onClick={() => setAudioEditing(false)}
                    >
                      Cancel
                    </button>
                  </div>
                </>
              ) : (
                <>
                  <p className="modal-transcript">{audioView.extracted_text}</p>
                  <div className="action-row">
                    <button
                      type="button"
                      className="action-btn"
                      onClick={startAudioEdit}
                    >
                      <Icon name="edit" />
                      Edit
                    </button>
                    {audioView.path && (
                      <button
                        type="button"
                        className="action-btn"
                        onClick={downloadAudioClip}
                      >
                        <Icon name="download" />
                        Audio
                      </button>
                    )}
                    <button
                      type="button"
                      className="action-btn"
                      onClick={downloadTranscript}
                    >
                      <Icon name="download" />
                      Text
                    </button>
                    <button
                      type="button"
                      className="action-btn danger"
                      onClick={() => setAudioConfirm((c) => !c)}
                    >
                      <Icon name="trash" />
                      Delete
                    </button>
                  </div>
                  {audioConfirm && (
                    <div
                      className="deep-confirm audio-confirm"
                      role="alertdialog"
                    >
                      <p>Delete this transcript and its clip?</p>
                      <button
                        type="button"
                        className="modal-danger"
                        onClick={deleteAudio}
                      >
                        Delete
                      </button>
                      <button
                        type="button"
                        className="deep-cancel-btn"
                        onClick={() => setAudioConfirm(false)}
                      >
                        Cancel
                      </button>
                    </div>
                  )}
                </>
              )}
            </div>
          </div>
        </div>
      )}

      {settingsOpen && (
        <div className="modal-backdrop" onClick={() => setSettingsOpen(false)}>
          <div
            className="modal"
            role="dialog"
            aria-modal="true"
            aria-label="Settings"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="modal-inner">
              <div className="modal-head">
                <span>Settings</span>
                <button
                  className="lb-btn"
                  onClick={() => setSettingsOpen(false)}
                  aria-label="Close"
                >
                  <svg viewBox="0 0 24 24" aria-hidden="true">
                    <path d="M6 6l12 12M18 6L6 18" />
                  </svg>
                </button>
              </div>

              <section className="modal-section">
                <span className="modal-label">License</span>
                {license?.state === "licensed" ? (
                  <>
                    <p className="modal-stat">
                      Licensed{license.email ? ` to ${license.email}` : ""} ·
                      key {license.key_hint}
                    </p>
                    <p className="modal-hint">
                      Last verified {fmtWhen(license.last_validated)}.
                      Deactivate this PC to free your key for another computer.
                    </p>
                    {confirmDeactivate ? (
                      <div className="modal-row">
                        <span className="modal-hint">
                          Nery will lock on this PC until you activate again.
                        </span>
                        <button
                          className="modal-danger"
                          onClick={deactivateKey}
                        >
                          Yes, deactivate
                        </button>
                        <button
                          className="deep-cancel-btn"
                          onClick={() => setConfirmDeactivate(false)}
                        >
                          Cancel
                        </button>
                      </div>
                    ) : (
                      <div className="modal-row">
                        <button
                          className="modal-danger"
                          disabled={licenseBusy === "deactivate"}
                          onClick={() => setConfirmDeactivate(true)}
                        >
                          {licenseBusy === "deactivate"
                            ? "Deactivating…"
                            : "Deactivate this PC"}
                        </button>
                      </div>
                    )}
                  </>
                ) : (
                  <>
                    <p className="modal-stat">
                      {license
                        ? locked
                          ? license.unverified
                            ? "License could not be verified"
                            : "Free trial ended"
                          : `Free trial: ${fmtLeft(license.secs_left)} left`
                        : "Loading…"}
                    </p>
                    <p className="modal-hint">
                      {license
                        ? `${license.trial_days} days free, then a one-time ${license.price} purchase. No subscription.`
                        : ""}
                    </p>
                    <div className="modal-row">
                      <button
                        className="deep-index-btn"
                        onClick={() => setPaywallOpen(true)}
                      >
                        {license ? `Buy · ${license.price}` : "Buy"} or enter
                        key
                      </button>
                    </div>
                  </>
                )}
                {licenseErr && !paywallOpen && (
                  <p className="modal-hint warn">{licenseErr}</p>
                )}
              </section>

              <section className="modal-section">
                <label htmlFor="retention">Auto-delete captures after</label>
                <select
                  id="retention"
                  className="modal-select"
                  value={retentionDays}
                  onChange={(e) => changeRetention(Number(e.target.value))}
                >
                  {RETENTION_OPTIONS.map((o) => (
                    <option key={o.value} value={o.value}>
                      {o.label}
                    </option>
                  ))}
                </select>
                <p className="modal-hint">
                  Checked at launch and every 6 hours. Only Nery's own captures
                  are deleted, never your screenshots folder.
                </p>
              </section>

              <section className="modal-section">
                <span className="modal-label">Background AI</span>
                <label className="modal-check">
                  <input
                    type="checkbox"
                    checked={autoDescribe}
                    onChange={(e) => changeAutoDescribe(e.target.checked)}
                  />
                  <span>Describe new captures with AI as they arrive</span>
                </label>
                <p className="modal-hint warn">
                  Uses CPU continuously while capturing.
                </p>
                <p className="modal-hint">
                  Off by default. With it off, images without text are only
                  described when you search for them.
                </p>
              </section>

              <section className="modal-section">
                <span className="modal-label">Audio</span>
                <select
                  className="modal-select"
                  value={audioSource}
                  onChange={(e) =>
                    changeAudioSettings(
                      e.target.value as "mic" | "system",
                      saveAudio,
                    )
                  }
                  aria-label="Audio source"
                >
                  <option value="mic">Microphone</option>
                  <option value="system">System audio (what you hear)</option>
                </select>
                <select
                  className="modal-select"
                  value={speechModel}
                  onChange={(e) =>
                    changeAudioSettings(
                      audioSource,
                      saveAudio,
                      e.target.value as "fast" | "balanced" | "best",
                    )
                  }
                  aria-label="Speech model"
                >
                  <option value="fast">Fast (~60 MB, least accurate)</option>
                  <option value="balanced">Balanced (~180 MB)</option>
                  <option value="best">Best (~570 MB, needs a fast CPU)</option>
                </select>
                <select
                  className="modal-select"
                  value={speechLang}
                  onChange={(e) =>
                    changeAudioSettings(
                      audioSource,
                      saveAudio,
                      speechModel,
                      e.target.value,
                    )
                  }
                  aria-label="Spoken language"
                >
                  <option value="auto">Language: auto-detect</option>
                  <option value="en">English</option>
                  <option value="tl">Filipino (Tagalog)</option>
                  <option value="es">Spanish</option>
                  <option value="fr">French</option>
                  <option value="de">German</option>
                  <option value="pt">Portuguese</option>
                  <option value="ja">Japanese</option>
                  <option value="ko">Korean</option>
                  <option value="zh">Chinese</option>
                </select>
                <p className="modal-hint">
                  Applies the next time you start Audio Capture. A new model
                  downloads once. If you mostly speak one language, pick it:
                  that is more accurate than auto-detect.
                </p>
                <label className="modal-check">
                  <input
                    type="checkbox"
                    checked={saveAudio}
                    onChange={(e) =>
                      changeAudioSettings(audioSource, e.target.checked)
                    }
                  />
                  <span>Keep audio clips so I can play them back</span>
                </label>
                <p className="modal-hint warn">
                  Clips with speech are stored as WAV files, about 115 MB per
                  hour of continuous speech. Auto-delete removes them with the
                  transcript.
                </p>
              </section>

              <section className="modal-section">
                <span className="modal-label">Floating controls</span>
                <label className="modal-check">
                  <input
                    type="checkbox"
                    checked={floatOn}
                    onChange={(e) => changeFloat(e.target.checked)}
                  />
                  <span>Show the floating control button</span>
                </label>
                <p className="modal-hint">
                  Pause, stop, toggle screen or audio, and open Nery from
                  anywhere. It shrinks to a small button after 5 seconds of
                  inactivity. Drag it by the logo. Ctrl/Cmd+Alt+F shows or hides
                  it. Nery asks the OS to keep it out of its own captures.
                </p>
              </section>

              <section className="modal-section">
                <span className="modal-label">Monitors to capture</span>
                <div className="modal-row">
                  {Array.from({ length: monitorCount }, (_, i) => (
                    <label className="modal-check" key={i}>
                      <input
                        type="checkbox"
                        checked={captureMonitors.includes(i)}
                        onChange={() => toggleMonitor(i)}
                      />
                      <span>Monitor {i + 1}</span>
                    </label>
                  ))}
                </div>
                <p className="modal-hint">Applies to the next capture tick.</p>
              </section>

              <section className="modal-section">
                <span className="modal-label">Privacy</span>
                <p className="modal-hint">
                  Pause capture while any of these appear in the focused app
                  name or window title (one per line, e.g. 1Password, Bank).
                  Ctrl/Cmd+Alt+P pauses and resumes everything, screen and
                  audio.
                </p>
                <textarea
                  className="modal-textarea"
                  value={privacyApps}
                  onChange={(e) => setPrivacyApps(e.target.value)}
                  onBlur={savePrivacyApps}
                  placeholder={"1Password\nBank"}
                  spellCheck={false}
                />
              </section>

              <section className="modal-section">
                <span className="modal-label">Storage</span>
                <p className="modal-stat">
                  {!stats
                    ? "Loading…"
                    : stats.total_images === 0
                      ? "No captures yet"
                      : `${stats.total_images} capture${stats.total_images === 1 ? "" : "s"} · ${fmtBytes(stats.total_bytes)}${
                          stats.oldest
                            ? ` · oldest: ${fmtDay(stats.oldest)}`
                            : ""
                        }`}
                </p>
              </section>

              <section className="modal-section">
                <span className="modal-label">Delete now</span>
                {!confirmPurge ? (
                  <div className="modal-row">
                    <select
                      className="modal-select"
                      value={purgeDays}
                      onChange={(e) => setPurgeDays(Number(e.target.value))}
                      aria-label="Delete captures older than"
                    >
                      <option value={7}>7 days</option>
                      <option value={30}>30 days</option>
                      <option value={90}>90 days</option>
                    </select>
                    <button
                      className="modal-danger"
                      disabled={purging}
                      onClick={() => setConfirmPurge(true)}
                    >
                      {purging
                        ? "Deleting…"
                        : `Delete captures older than ${purgeDays} days`}
                    </button>
                  </div>
                ) : (
                  <div className="modal-row">
                    <span className="modal-hint">
                      This permanently deletes the images and their text.
                    </span>
                    <button className="modal-danger" onClick={runPurge}>
                      Yes, delete
                    </button>
                    <button
                      className="deep-cancel-btn"
                      onClick={() => setConfirmPurge(false)}
                    >
                      Cancel
                    </button>
                  </div>
                )}
                {purgeMsg && <p className="modal-hint">{purgeMsg}</p>}
              </section>
            </div>
          </div>
        </div>
      )}
      {paywallOpen && license && license.state !== "licensed" && (
        <div className="modal-backdrop" onClick={() => setPaywallOpen(false)}>
          <div
            className="modal"
            role="dialog"
            aria-modal="true"
            aria-label="Nery license"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="modal-inner">
              <div className="modal-head">
                <span>{locked ? "Unlock Nery" : "Welcome to Nery"}</span>
                <button
                  className="lb-btn"
                  onClick={() => setPaywallOpen(false)}
                  aria-label="Close"
                >
                  <svg viewBox="0 0 24 24" aria-hidden="true">
                    <path d="M6 6l12 12M18 6L6 18" />
                  </svg>
                </button>
              </div>

              <section className="modal-section">
                <p className="license-lead">
                  {locked
                    ? license.unverified
                      ? "Nery could not re-check your license for more than 14 days. Connect to the internet and press Verify now."
                      : `Your ${license.trial_days}-day free trial has ended. Capture, folder scanning and AI search are paused.`
                    : `Your ${license.trial_days}-day free trial is active. Everything works until ${fmtWhen(license.trial_ends_at)} (${fmtLeft(license.secs_left)} left).`}
                </p>
                <div className="license-price">
                  <b>{license.price}</b>
                  <span>one-time · no subscription · yours to keep</span>
                </div>
                <ul className="license-list">
                  <li>
                    Pay once on Pocketsflow and your license key arrives by
                    email.
                  </li>
                  <li>
                    Paste the key below to unlock this PC. To move Nery to
                    another PC, deactivate it here first in Settings.
                  </li>
                  <li>
                    Nery goes online only to activate and to re-check your
                    license about once a day. It keeps working offline for up to
                    14 days between checks.
                  </li>
                  <li>
                    Your captures never leave your PC. The license check sends
                    only your key and an anonymous device ID.
                  </li>
                  {locked && (
                    <li>
                      Your existing captures stay on your PC. You can still
                      browse, search, export and delete them.
                    </li>
                  )}
                </ul>
                <div className="modal-row">
                  <button className="deep-index-btn" onClick={buyNow}>
                    Buy Nery · {license.price}
                  </button>
                </div>
              </section>

              <section className="modal-section">
                <label htmlFor="license-key">Already have a key?</label>
                <div className="modal-row">
                  <input
                    id="license-key"
                    className="modal-input"
                    type="text"
                    value={licenseKey}
                    onChange={(e) => setLicenseKey(e.target.value)}
                    onKeyDown={(e) => e.key === "Enter" && activateKey()}
                    placeholder="XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX"
                    spellCheck={false}
                    autoComplete="off"
                  />
                  <button
                    className="deep-index-btn"
                    disabled={licenseBusy === "activate" || !licenseKey.trim()}
                    onClick={activateKey}
                  >
                    {licenseBusy === "activate" ? "Activating…" : "Activate"}
                  </button>
                </div>
                {license.unverified && (
                  <div className="modal-row">
                    <button
                      className="deep-cancel-btn"
                      disabled={licenseBusy === "verify"}
                      onClick={verifyNow}
                    >
                      {licenseBusy === "verify" ? "Checking…" : "Verify now"}
                    </button>
                  </div>
                )}
                {licenseErr && <p className="modal-hint warn">{licenseErr}</p>}
              </section>
            </div>
          </div>
        </div>
      )}
      {toast && (
        <div className="toast" role="status">
          {toast}
        </div>
      )}
    </>
  );
}

export default Root;
