import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { Markdown } from "./Markdown";

export type ChatHit = {
  id: number;
  path: string;
  filename: string;
  extracted_text: string;
  created_at: number;
  kind?: "screen" | "audio" | "summary" | "meeting";
  app?: string;
  title?: string;
  url?: string;
  end_ts?: number;
  session_id?: number;
  snippet?: string;
};

type Message = {
  id: number;
  role: string;
  content: string;
  engine: string;
  sources: (ChatHit | null)[];
};
type ChatRow = { id: number; title: string; updated_at: number };
type Usage = {
  cloud: boolean;
  usage: { used: number; limit: number; resets_at: string } | null;
};

const IDEAS = [
  "What was I doing in the last hour?",
  "What did I work on yesterday afternoon?",
  "What was said in my last meeting?",
  "Where did I see something about invoices?",
];

let lastChat: number | null = null;

const badge = (kind?: string) =>
  kind === "audio"
    ? "badge-audio"
    : kind === "screen" || !kind
      ? "badge-screen"
      : "badge-ai";

const usageLine = (u: Usage) => {
  if (!u.cloud) return "Local AI on this PC";
  if (!u.usage) return "Cloud AI";
  const reset = new Date(u.usage.resets_at);
  if (reset.getTime() <= Date.now()) return "Cloud AI · limit has reset";
  return `Cloud AI · ${u.usage.used} of ${u.usage.limit} messages · resets ${reset.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" })}`;
};

export function ChatPanel({
  locked,
  onOpen,
  onNeedLicense,
}: {
  locked: boolean;
  onOpen: (h: ChatHit) => void;
  onNeedLicense: () => void;
}) {
  const [chats, setChats] = useState<ChatRow[]>([]);
  const [chat, setChat] = useState<number | null>(lastChat);
  const [messages, setMessages] = useState<Message[]>([]);
  const [draft, setDraft] = useState("");
  const [answer, setAnswer] = useState("");
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState("");
  const [err, setErr] = useState("");
  const [shown, setShown] = useState<(ChatHit | null)[] | null>(null);
  const [confirm, setConfirm] = useState<number | null>(null);
  const [usage, setUsage] = useState<Usage>({ cloud: false, usage: null });
  const askRef = useRef(0);
  const chatRef = useRef<number | null>(lastChat);
  const endRef = useRef<HTMLDivElement>(null);

  const select = (id: number | null) => {
    chatRef.current = id;
    lastChat = id;
    setChat(id);
  };

  const refresh = () => {
    invoke<ChatRow[]>("list_chats")
      .then(setChats)
      .catch(() => {});
    invoke<Usage>("get_chat_usage")
      .then(setUsage)
      .catch(() => {});
  };

  const loadMessages = async (id: number) => {
    const list = await invoke<Message[]>("get_chat", { id });
    if (chatRef.current === id) setMessages(list);
  };

  const openChat = (id: number | null) => {
    select(id);
    setMessages([]);
    setShown(null);
    setNotice("");
    setErr("");
    setAnswer("");
    setConfirm(null);
    if (id !== null) loadMessages(id).catch((e) => setErr(String(e)));
  };

  useEffect(() => {
    refresh();
    if (lastChat !== null) loadMessages(lastChat).catch(() => {});
    const un: Array<() => void> = [];
    let dead = false;
    const on = <T extends { askId: number }>(
      name: string,
      handle: (p: T) => void,
    ) =>
      listen<T>(name, (e) => {
        if (e.payload.askId === askRef.current) handle(e.payload);
      }).then((fn) => (dead ? fn() : un.push(fn)));
    on<{ askId: number; chatId: number }>("ask-chat", (p) => {
      select(p.chatId);
      loadMessages(p.chatId).catch(() => {});
    });
    on<{ askId: number; sources: ChatHit[] }>("ask-sources", (p) =>
      setShown((s) => (s ? p.sources : s)),
    );
    on<{ askId: number; token: string }>("ask-token", (p) =>
      setAnswer((a) => a + p.token),
    );
    on<{ askId: number; message: string }>("ask-notice", (p) =>
      setNotice((n) => `${n} ${p.message}`.trim()),
    );
    return () => {
      dead = true;
      un.forEach((fn) => fn());
      invoke("cancel_ask").catch(() => {});
    };
  }, []);

  useEffect(() => {
    endRef.current?.scrollIntoView({ block: "nearest" });
  }, [messages, answer]);

  const send = async (text: string) => {
    const message = text.trim();
    if (!message || busy || locked) return;
    const id = Date.now();
    askRef.current = id;
    setDraft("");
    setAnswer("");
    setNotice("");
    setErr("");
    setBusy(true);
    try {
      await invoke("send_chat", {
        chatId: chatRef.current,
        message,
        askId: id,
      });
    } catch (e) {
      if (String(e).includes("LICENSE_REQUIRED")) onNeedLicense();
      else setErr(String(e));
    } finally {
      if (chatRef.current !== null)
        await loadMessages(chatRef.current).catch(() => {});
      if (askRef.current === id) {
        setBusy(false);
        setAnswer("");
      }
      refresh();
    }
  };

  const stop = () => {
    invoke("cancel_ask").catch(() => {});
    askRef.current = 0;
    setBusy(false);
    setAnswer("");
  };

  const remove = async (id: number) => {
    try {
      await invoke("delete_chat", { id });
      if (chatRef.current === id) openChat(null);
      setConfirm(null);
      refresh();
    } catch (e) {
      setErr(String(e));
    }
  };

  return (
    <section className={`chat${shown ? " with-sources" : ""}`}>
      <aside className="chat-list">
        <button
          type="button"
          className="deep-index-btn"
          disabled={busy}
          onClick={() => openChat(null)}
        >
          New chat
        </button>
        {chats.map((c) => (
          <div
            key={c.id}
            className={`chat-row${c.id === chat ? " active" : ""}`}
          >
            <button
              type="button"
              className="chat-title"
              disabled={busy}
              title={c.title}
              onClick={() => openChat(c.id)}
            >
              {c.title}
            </button>
            {confirm === c.id ? (
              <button
                type="button"
                className="see-more-btn"
                onClick={() => remove(c.id)}
              >
                Delete?
              </button>
            ) : (
              <button
                type="button"
                className="chat-delete"
                aria-label="Delete chat"
                disabled={busy}
                onClick={() => setConfirm(c.id)}
              >
                ×
              </button>
            )}
          </div>
        ))}
      </aside>

      <div className="chat-main">
        <p className="modal-hint">{usageLine(usage)}</p>
        <div className="chat-scroll">
          {messages.length === 0 && !busy && (
            <>
              <p className="chat-greeting">How may I help you?</p>
            <div className="ask-chips">
              {IDEAS.map((i) => (
                <button
                  key={i}
                  type="button"
                  className="chip"
                  disabled={locked}
                  onClick={() => send(i)}
                >
                  {i}
                </button>
              ))}
            </div>
            </>
          )}
          {messages.map((m) =>
            m.role === "user" ? (
              <div key={m.id} className="bubble user">
                {m.content}
              </div>
            ) : (
              <div key={m.id} className="bubble">
                <Markdown
                  text={m.content}
                  onCite={(n) => {
                    const hit = m.sources[n - 1];
                    setShown(m.sources);
                    if (hit) onOpen(hit);
                  }}
                  citeValid={(n) => !!m.sources[n - 1]}
                />
                <div className="bubble-foot">
                  <span>{m.engine === "cloud" ? "Cloud" : "Local"}</span>
                  {m.sources.length > 0 && (
                    <button
                      type="button"
                      className="see-more-btn"
                      onClick={() => setShown(m.sources)}
                    >
                      Sources ({m.sources.length})
                    </button>
                  )}
                </div>
              </div>
            ),
          )}
          {busy && (
            <div className="bubble" role="status">
              {answer ? (
                <Markdown text={answer} />
              ) : (
                <span className="spinner" aria-hidden="true" />
              )}
            </div>
          )}
          <div ref={endRef} />
        </div>
        {notice && (
          <p className="modal-hint" role="status">
            {notice}
          </p>
        )}
        {err && <p className="status error">{err}</p>}
        {locked && (
          <p className="modal-hint warn">
            Ask Nery is paused until you unlock Nery.
          </p>
        )}
        <div className="ask-box">
          <textarea
            className="ask-input chat-input"
            rows={2}
            value={draft}
            placeholder="Message Nery…"
            aria-label="Message Nery"
            disabled={locked}
            autoFocus
            onChange={(e) => setDraft(e.target.value)}
            onKeyDown={(e) => {
              if (
                e.key === "Enter" &&
                !e.shiftKey &&
                !e.nativeEvent.isComposing
              ) {
                e.preventDefault();
                send(draft);
              }
            }}
          />
          {busy ? (
            <button type="button" className="deep-cancel-btn" onClick={stop}>
              Stop
            </button>
          ) : (
            <button
              type="button"
              className="deep-index-btn"
              disabled={locked || !draft.trim()}
              onClick={() => send(draft)}
            >
              Send
            </button>
          )}
        </div>
      </div>

      {shown && (
        <aside className="chat-sources">
          <div className="now-head">
            <span className="modal-label">Sources</span>
            <button
              type="button"
              className="see-more-btn"
              onClick={() => setShown(null)}
            >
              Close
            </button>
          </div>
          {shown.map((h, i) =>
            h ? (
              <button
                key={`${h.kind}-${h.id}`}
                type="button"
                className="src-card"
                onClick={() => onOpen(h)}
              >
                <span className="src-n">{i + 1}</span>
                <span className="src-body">
                  <span className="src-head">
                    <span className={`badge ${badge(h.kind)}`}>
                      {(h.kind ?? "screen").toUpperCase()}
                    </span>
                    {new Date(h.created_at * 1000).toLocaleString()}
                    {h.app ? ` · ${h.app}` : ""}
                  </span>
                  <span className="src-text">
                    {h.snippet || h.extracted_text}
                  </span>
                </span>
              </button>
            ) : (
              <p key={`gone-${i}`} className="modal-hint">
                [{i + 1}] Deleted from your history.
              </p>
            ),
          )}
        </aside>
      )}
    </section>
  );
}
