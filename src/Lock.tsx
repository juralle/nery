import {
  useEffect,
  useState,
  type MouseEvent as ReactMouseEvent,
  type ReactNode,
} from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

type Method = "hello" | "pin";

type LockStatus = {
  locked: boolean;
  enabled: boolean;
  method: Method | null;
  has_pin: boolean;
  hello: boolean;
  idle_minutes: number;
  lock_on_hide: boolean;
};

const IDLE_OPTIONS = [
  { value: 1, label: "1 minute" },
  { value: 5, label: "5 minutes" },
  { value: 15, label: "15 minutes" },
  { value: 0, label: "Never" },
];

function useLockStatus(pollMs = 0) {
  const [status, setStatus] = useState<LockStatus | null>(null);

  const refresh = () =>
    invoke<LockStatus>("get_lock_status")
      .then(setStatus)
      .catch(() => {});

  useEffect(() => {
    const un = listen<{ locked: boolean }>("lock-state", (e) => {
      setStatus((s) => s && { ...s, locked: e.payload.locked });
      refresh();
    });
    un.then(refresh).catch(() => {});
    refresh();
    const timer = pollMs ? window.setInterval(refresh, pollMs) : undefined;
    window.addEventListener("focus", refresh);
    return () => {
      window.removeEventListener("focus", refresh);
      window.clearInterval(timer);
      un.then((fn) => fn()).catch(() => {});
    };
  }, []);

  return { status, refresh };
}

function LockedMain({ status, mark }: { status: LockStatus; mark: ReactNode }) {
  const [pin, setPin] = useState("");
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");

  const run = async (cmd: string, args?: Record<string, unknown>) => {
    setBusy(true);
    setErr("");
    try {
      await invoke(cmd, args);
    } catch (e) {
      setErr(String(e));
    } finally {
      setPin("");
      setBusy(false);
    }
  };

  const pinFirst = status.method === "pin" && status.has_pin;
  const windowsLabel = pinFirst
    ? "Forgot PIN? Verify with Windows"
    : status.hello
      ? "Unlock with Windows Hello"
      : "Unlock with Windows password";

  return (
    <main className="lock-screen">
      <div className="lock-mark">{mark}</div>
      <h1>Nery is locked</h1>
      {!pinFirst && (
        <button
          type="button"
          className="deep-index-btn"
          disabled={busy}
          onClick={() => run("unlock_with_windows_hello")}
          autoFocus
        >
          {windowsLabel}
        </button>
      )}
      {status.has_pin && (
        <div className="modal-row lock-pin">
          <input
            className="modal-input"
            type="password"
            inputMode="numeric"
            maxLength={12}
            placeholder="PIN"
            aria-label="PIN"
            value={pin}
            disabled={busy}
            autoFocus={pinFirst}
            onChange={(e) => setPin(e.target.value.replace(/\D/g, ""))}
            onKeyDown={(e) =>
              e.key === "Enter" && pin && run("unlock_with_pin", { pin })
            }
          />
          <button
            type="button"
            className="deep-index-btn"
            disabled={busy || !pin}
            onClick={() => run("unlock_with_pin", { pin })}
          >
            Unlock
          </button>
        </div>
      )}
      {pinFirst && (
        <button
          type="button"
          className="deep-cancel-btn"
          disabled={busy}
          onClick={() => run("unlock_with_windows_hello")}
        >
          {windowsLabel}
        </button>
      )}
      {err && (
        <p className="modal-hint warn" role="alert">
          {err}
        </p>
      )}
    </main>
  );
}

function LockedTray({ mark }: { mark: ReactNode }) {
  return (
    <div className="tray-panel">
      <div className="tray-head">
        <span className="tray-mark">{mark}</span>
        <span className="tray-title">Nery is locked</span>
      </div>
      <button
        type="button"
        className="deep-cancel-btn"
        onClick={() => invoke("stop_all_capture")}
      >
        Stop all capture
      </button>
      <div className="tray-foot">
        <button
          type="button"
          className="deep-index-btn"
          onClick={() => invoke("open_main_window")}
        >
          Unlock Nery
        </button>
        <button
          type="button"
          className="modal-danger"
          onClick={() => invoke("quit_app")}
        >
          Quit
        </button>
      </div>
    </div>
  );
}

function LockedFloat({ mark }: { mark: ReactNode }) {
  useEffect(() => {
    invoke("float_set_collapsed", { collapsed: false }).catch(() => {});
  }, []);

  const drag = (e: ReactMouseEvent) => {
    if (e.button === 0) invoke("float_start_drag").catch(() => {});
  };

  return (
    <div className="float-pill held">
      <div className="fl-grip" onMouseDown={drag} title="Drag to move">
        {mark}
      </div>
      <button
        type="button"
        className="fl-btn fl-text"
        onClick={() => invoke("open_main_window")}
      >
        Unlock Nery
      </button>
      <button
        type="button"
        className="fl-btn fl-text danger"
        onClick={() => invoke("stop_all_capture")}
      >
        Stop capture
      </button>
    </div>
  );
}

export function LockGate({
  label,
  mark,
  children,
}: {
  label: string;
  mark: ReactNode;
  children: ReactNode;
}) {
  const { status } = useLockStatus(label === "main" ? 0 : 2000);
  if (!status) return null;
  if (!status.locked) return <>{children}</>;
  if (label === "tray") return <LockedTray mark={mark} />;
  if (label === "float") return <LockedFloat mark={mark} />;
  return <LockedMain status={status} mark={mark} />;
}

export function SecuritySettings() {
  const { status, refresh } = useLockStatus();
  const [method, setMethod] = useState<Method | null>(null);
  const [current, setCurrent] = useState("");
  const [pin, setPin] = useState("");
  const [again, setAgain] = useState("");
  const [msg, setMsg] = useState("");
  const [busy, setBusy] = useState(false);

  if (!status) return null;

  const chosen =
    method ??
    status.method ??
    (status.hello ? "hello" : ("pin" as const));

  const run = async (
    cmd: string,
    args?: Record<string, unknown>,
    done = "",
  ) => {
    setBusy(true);
    setMsg("");
    try {
      await invoke(cmd, args);
      setMsg(done);
      setCurrent("");
      setPin("");
      setAgain("");
    } catch (e) {
      setMsg(String(e));
    } finally {
      await refresh();
      setBusy(false);
    }
  };

  const save = (
    change: Partial<{
      enabled: boolean;
      method: Method;
      idleMinutes: number;
      lockOnHide: boolean;
    }>,
  ) =>
    run("set_lock_settings", {
      enabled: status.enabled,
      method: chosen,
      idleMinutes: status.idle_minutes,
      lockOnHide: status.lock_on_hide,
      current: current || null,
      ...change,
    });

  const pinInput = (
    value: string,
    set: (v: string) => void,
    placeholder: string,
  ) => (
    <input
      className="modal-input"
      type="password"
      inputMode="numeric"
      maxLength={12}
      autoComplete="off"
      placeholder={placeholder}
      aria-label={placeholder}
      value={value}
      onChange={(e) => set(e.target.value.replace(/\D/g, ""))}
    />
  );

  return (
    <section className="modal-section">
      <span className="modal-label">Security</span>
      <label className="modal-check">
        <input
          type="checkbox"
          checked={status.enabled}
          disabled={busy}
          onChange={(e) => save({ enabled: e.target.checked })}
        />
        <span>Require unlock to view history</span>
      </label>
      <select
        className="modal-select"
        aria-label="Unlock method"
        value={chosen}
        disabled={busy}
        onChange={(e) => {
          const next = e.target.value as Method;
          setMethod(next);
          if (status.enabled) save({ method: next });
        }}
      >
        <option value="hello" disabled={!status.hello}>
          Windows Hello{status.hello ? "" : " (not set up on this PC)"}
        </option>
        <option value="pin">Nery PIN</option>
      </select>

      {status.has_pin && pinInput(current, setCurrent, "Current PIN")}
      <div className="modal-row">
        {pinInput(pin, setPin, status.has_pin ? "New PIN" : "PIN (4–12 digits)")}
        {pinInput(again, setAgain, "Repeat PIN")}
      </div>
      <div className="modal-row">
        <button
          type="button"
          className="deep-cancel-btn"
          disabled={busy || pin.length < 4 || pin !== again}
          onClick={() =>
            run(
              "set_local_pin",
              { pin, current: current || null },
              "PIN saved",
            )
          }
        >
          {status.has_pin ? "Change PIN" : "Set PIN"}
        </button>
        {status.has_pin && (
          <button
            type="button"
            className="modal-danger"
            disabled={busy}
            onClick={() =>
              run(
                "clear_local_pin",
                { current: current || null },
                "PIN removed",
              )
            }
          >
            Remove PIN
          </button>
        )}
      </div>
      {status.has_pin && (
        <p className="modal-hint">
          Forgot your PIN? Leave “Current PIN” empty and Windows will verify you
          instead.
        </p>
      )}

      <label htmlFor="lock-idle">Lock when the PC is idle for</label>
      <select
        id="lock-idle"
        className="modal-select"
        value={status.idle_minutes}
        disabled={busy}
        onChange={(e) => save({ idleMinutes: Number(e.target.value) })}
      >
        {IDLE_OPTIONS.map((o) => (
          <option key={o.value} value={o.value}>
            {o.label}
          </option>
        ))}
      </select>
      <label className="modal-check">
        <input
          type="checkbox"
          checked={status.lock_on_hide}
          disabled={busy}
          onChange={(e) => save({ lockOnHide: e.target.checked })}
        />
        <span>Lock when Nery is minimized or closed to the tray</span>
      </label>
      <div className="modal-row">
        <button
          type="button"
          className="deep-cancel-btn"
          disabled={busy || !status.enabled}
          onClick={() => run("lock_now")}
        >
          Lock now
        </button>
        <span className="modal-hint">Ctrl+Alt+L</span>
      </div>
      {msg && (
        <p className="modal-hint warn" role="status">
          {msg}
        </p>
      )}
    </section>
  );
}
