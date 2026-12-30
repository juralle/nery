import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

type Status = {
  state: "missing" | "active" | "expired" | "disabled";
  reason: string | null;
  days_left: number;
  expires_at: number;
  validated_at: number;
  key_hint: string;
  usage: { used: number; limit: number; resets_at: string } | null;
  deep: boolean;
  recap: boolean;
  transcribe: boolean;
  base_ok: boolean;
  configured: boolean;
  test_mode: boolean;
  cloud: boolean;
  mcp: boolean;
  mcp_url: string;
  mcp_error: string;
  mcp_token: string;
  desktop_config: string;
  http_config: string;
};

const when = (sec: number) =>
  sec ? new Date(sec * 1000).toLocaleString() : "never";

const label = (s: Status) => {
  if (s.state === "active")
    return `Active, ${s.days_left} day${s.days_left === 1 ? "" : "s"} left`;
  if (s.state === "expired") return "Expired";
  if (s.state === "disabled") return "Disabled";
  return "Not active";
};

export function NeryAISettings() {
  const [s, setS] = useState<Status | null>(null);
  const [key, setKey] = useState("");
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState({ mcp: false, text: "" });
  const [confirm, setConfirm] = useState(false);
  const [showToken, setShowToken] = useState(false);

  const load = () =>
    invoke<Status>("get_cloud_status")
      .then(setS)
      .catch((e) => setNote({ mcp: false, text: String(e) }));

  useEffect(() => {
    load();
    window.addEventListener("focus", load);
    return () => window.removeEventListener("focus", load);
  }, []);

  if (!s)
    return note.text ? <p className="modal-hint warn">{note.text}</p> : null;

  const say = (text: string, mcp = false) => setNote({ mcp, text });

  const run = async (
    cmd: string,
    args?: Record<string, unknown>,
    done = "",
    mcp = false,
  ) => {
    setBusy(true);
    say("", mcp);
    try {
      await invoke(cmd, args);
      say(done, mcp);
      return true;
    } catch (e) {
      say(String(e), mcp);
      return false;
    } finally {
      await load();
      setBusy(false);
    }
  };

  const options = (
    change: Partial<{
      cloud: boolean;
      mcp: boolean;
      deep: boolean;
      recap: boolean;
      transcribe: boolean;
    }>,
  ) =>
    run(
      "set_cloud_options",
      {
        cloud: s.cloud,
        mcp: s.mcp,
        deep: s.deep,
        recap: s.recap,
        transcribe: s.transcribe,
        ...change,
      },
      "",
      "mcp" in change,
    );

  const activate = async () => {
    if (
      await run(
        "activate_cloud_pass",
        { key: key.trim() },
        "Pass activated. Turn on cloud AI below.",
      )
    )
      setKey("");
  };

  const copy = (text: string, what: string) =>
    navigator.clipboard
      .writeText(text)
      .then(() => say(`${what} copied`, true))
      .catch(() => say("Could not copy. Select the text and copy it.", true));

  const hasPass = s.state !== "missing";

  return (
    <>
      <section className="modal-section">
        <span className="modal-label">Nery AI (optional cloud answers)</span>
        <p className="modal-stat">
          {label(s)}
          {s.key_hint ? ` · key ****${s.key_hint}` : ""}
          {s.test_mode ? " · test build" : ""}
        </p>
        <p className="modal-hint">
          $5 one-time 30-day pass, no auto-renewal. The 30 days start when you
          buy. It adds cloud AI, with a message limit that resets every 5 hours,
          and needs the free trial or a Nery license. The pass does not include the license.
        </p>
        {hasPass && (
          <p className="modal-hint">
            Expires {when(s.expires_at)}. Last validated {when(s.validated_at)}.
            {s.usage && new Date(s.usage.resets_at).getTime() > Date.now()
              ? ` Messages used: ${s.usage.used} of ${s.usage.limit}, resets ${new Date(s.usage.resets_at).toLocaleTimeString()}.`
              : ""}
          </p>
        )}
        {s.reason && <p className="modal-hint warn">{s.reason}</p>}
        {s.state === "expired" && (
          <p className="modal-hint warn">
            Nery now uses the AI on this PC. Buy a new pass to use cloud AI
            again.
          </p>
        )}
        {s.state === "active" && s.days_left <= 3 && (
          <p className="modal-hint warn">
            Your pass ends soon. A new pass counts 30 days from its purchase, so
            buying early does not add the days you have left.
          </p>
        )}
        {!s.base_ok && (
          <p className="modal-hint warn">
            Your trial has ended. Unlock Nery with a license before using Ask
            Nery.
          </p>
        )}
        {!s.configured && (
          <p className="modal-hint warn">
            Cloud answers are not set up in this build.
          </p>
        )}
        <div className="modal-row">
          <button
            type="button"
            className="deep-index-btn"
            onClick={() => run("open_cloud_checkout")}
          >
            {hasPass ? "Buy a new 30-day pass ($5)" : "Buy 30-day pass ($5)"}
          </button>
          {hasPass && (
            <button
              type="button"
              className="deep-cancel-btn"
              disabled={busy}
              onClick={() => run("refresh_cloud_pass", undefined, "Checked")}
            >
              Check now
            </button>
          )}
        </div>
        <div className="modal-row">
          <input
            className="modal-input"
            type="text"
            placeholder="Paste your pass key"
            aria-label="Pass key"
            autoComplete="off"
            spellCheck={false}
            value={key}
            onChange={(e) => setKey(e.target.value)}
            onKeyDown={(e) => e.key === "Enter" && key.trim() && activate()}
          />
          <button
            type="button"
            className="deep-index-btn"
            disabled={busy || !key.trim()}
            onClick={activate}
          >
            Activate
          </button>
        </div>
        {(
          [
            ["cloud", "Answer Ask Nery with cloud AI"],
            ["deep", "Deep index with cloud AI (uploads screenshots)"],
            ["recap", "Write recaps with cloud AI"],
            ["transcribe", "Transcribe audio with cloud AI (uploads voice clips)"],
          ] as const
        ).map(([name, text]) => (
          <label className="modal-check" key={name}>
            <input
              type="checkbox"
              checked={s[name]}
              disabled={busy || (!s[name] && s.state !== "active")}
              onChange={(e) => options({ [name]: e.target.checked })}
            />
            <span>{text}</span>
          </label>
        ))}
        <p className="modal-hint">
          Privacy: these are off until you turn them on. Chat sends your
          message, recent chat history, matching text, window titles, web
          addresses and app activity to our Cloudflare server and Google
          Gemini. Recaps send text from your history. Your database stays on
          this PC.
        </p>
        <p className="modal-hint warn">
          Cloud deep index uploads the screenshots themselves, including
          anything private visible in them. Passwords inside images cannot be
          masked. Cloud transcription uploads your voice recordings,
          including other voices they pick up. When offline, Nery uses the AI on this PC.
        </p>
        {hasPass &&
          (confirm ? (
            <div className="modal-row">
              <span className="modal-hint">
                Remove the pass from this PC? You can activate it again here or
                on another PC.
              </span>
              <button
                type="button"
                className="modal-danger"
                disabled={busy}
                onClick={async () => {
                  setConfirm(false);
                  await run(
                    "deactivate_cloud_pass",
                    undefined,
                    "Pass removed from this PC",
                  );
                }}
              >
                Yes, remove
              </button>
              <button
                type="button"
                className="deep-cancel-btn"
                onClick={() => setConfirm(false)}
              >
                Cancel
              </button>
            </div>
          ) : (
            <div className="modal-row">
              <button
                type="button"
                className="modal-danger"
                disabled={busy}
                onClick={() => setConfirm(true)}
              >
                Remove pass
              </button>
            </div>
          ))}
        {!note.mcp && note.text && (
          <p className="modal-hint warn" role="status">
            {note.text}
          </p>
        )}
      </section>

      <section className="modal-section">
        <span className="modal-label">AI app access (MCP)</span>
        <label className="modal-check">
          <input
            type="checkbox"
            checked={s.mcp}
            disabled={busy}
            onChange={(e) => options({ mcp: e.target.checked })}
          />
          <span>Let AI apps on this PC search my Nery history</span>
        </label>
        <p className="modal-hint">
          Off by default. Text returned to an AI app may be sent to that app's
          provider. Searches are refused while Nery is locked.
        </p>
        {s.mcp_error && <p className="modal-hint warn">{s.mcp_error}</p>}
        {s.mcp && (
          <>
            <p className="modal-stat">{s.mcp_url}</p>
            <p className="modal-stat">
              {showToken ? s.mcp_token : "Token hidden"}
            </p>
            <div className="modal-row">
              <button
                type="button"
                className="deep-cancel-btn"
                onClick={() => copy(s.mcp_url, "Address")}
              >
                Copy address
              </button>
              <button
                type="button"
                className="deep-cancel-btn"
                onClick={() => copy(s.mcp_token, "Token")}
              >
                Copy token
              </button>
              <button
                type="button"
                className="deep-cancel-btn"
                onClick={() => setShowToken((v) => !v)}
              >
                {showToken ? "Hide token" : "Show token"}
              </button>
              <button
                type="button"
                className="modal-danger"
                disabled={busy}
                onClick={() =>
                  run(
                    "rotate_mcp_token",
                    undefined,
                    "New token made. Update your AI app config.",
                    true,
                  )
                }
              >
                New token
              </button>
            </div>
            <span className="modal-label">Claude Desktop</span>
            <pre className="nery-ai-snippet">
              {showToken
                ? s.desktop_config
                : s.desktop_config.split(s.mcp_token).join("<token>")}
            </pre>
            <div className="modal-row">
              <button
                type="button"
                className="deep-cancel-btn"
                onClick={() => copy(s.desktop_config, "Claude Desktop config")}
              >
                Copy Claude Desktop config
              </button>
              <button
                type="button"
                className="deep-cancel-btn"
                onClick={() => copy(s.http_config, "HTTP config")}
              >
                Copy config for HTTP tools
              </button>
            </div>
          </>
        )}
        {note.mcp && note.text && (
          <p className="modal-hint warn" role="status">
            {note.text}
          </p>
        )}
      </section>
    </>
  );
}
