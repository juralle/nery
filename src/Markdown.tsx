import type { ReactNode } from "react";

type Block =
  | { t: "h"; level: number; text: string }
  | { t: "p"; lines: string[] }
  | { t: "ul" | "ol"; items: { text: string; depth: number }[] }
  | { t: "code"; text: string }
  | { t: "quote"; lines: string[] }
  | { t: "hr" }
  | { t: "chips"; label: string; items: string[] }
  | { t: "labeled"; label: string; items: string[] };

const BULLET = /^(\s*)([-*•–])\s+(.*)$/;
const NUMBERED = /^(\s*)(\d{1,3})[.)]\s+(.*)$/;
const HEADING = /^\s{0,3}(#{1,4})\s+(.*?)\s*#*\s*$/;
const CHIPS = /^\s*(?:[-*•]\s+)?(Topics|Tags):\s*(.+)$/i;
const LABELED = /^\s*(?:[-*•]\s+)?(Follow-ups?|Actions?|Decisions?):\s*(.+)$/i;

const splitList = (s: string, sep: RegExp) =>
  s
    .split(sep)
    .map((x) => x.trim().replace(/[.]$/, ""))
    .filter(Boolean);

function parseBlocks(src: string): Block[] {
  const lines = src.replace(/\r\n?/g, "\n").split("\n");
  const out: Block[] = [];
  let i = 0;

  const startsBlock = (l: string) =>
    HEADING.test(l) ||
    BULLET.test(l) ||
    NUMBERED.test(l) ||
    /^\s*```/.test(l) ||
    /^\s*>/.test(l) ||
    /^\s*([-*_])(\s*\1){2,}\s*$/.test(l) ||
    CHIPS.test(l) ||
    LABELED.test(l);

  while (i < lines.length) {
    const line = lines[i];

    if (line.trim() === "") {
      i++;
      continue;
    }

    if (/^\s*```/.test(line)) {
      const buf: string[] = [];
      i++;
      while (i < lines.length && !/^\s*```/.test(lines[i]))
        buf.push(lines[i++]);
      i++;
      out.push({ t: "code", text: buf.join("\n") });
      continue;
    }

    if (/^\s*([-*_])(\s*\1){2,}\s*$/.test(line)) {
      out.push({ t: "hr" });
      i++;
      continue;
    }

    const h = HEADING.exec(line);
    if (h) {
      out.push({ t: "h", level: h[1].length, text: h[2] });
      i++;
      continue;
    }

    const chips = CHIPS.exec(line);
    if (chips) {
      out.push({
        t: "chips",
        label: chips[1],
        items: splitList(chips[2], /[,;·]/),
      });
      i++;
      continue;
    }

    const lab = LABELED.exec(line);
    if (lab) {
      out.push({
        t: "labeled",
        label: lab[1],
        items: splitList(lab[2], /;|\s•\s/),
      });
      i++;
      continue;
    }

    if (/^\s*>/.test(line)) {
      const buf: string[] = [];
      while (i < lines.length && /^\s*>/.test(lines[i]))
        buf.push(lines[i++].replace(/^\s*>\s?/, ""));
      out.push({ t: "quote", lines: buf });
      continue;
    }

    const b = BULLET.exec(line);
    const n = NUMBERED.exec(line);
    if (b || n) {
      const ordered = !b;
      const items: { text: string; depth: number }[] = [];
      while (i < lines.length) {
        const m = (ordered ? NUMBERED : BULLET).exec(lines[i]);
        if (m && !CHIPS.test(lines[i]) && !LABELED.test(lines[i])) {
          items.push({
            text: m[3],
            depth: Math.min(
              2,
              Math.floor(m[1].replace(/\t/g, "  ").length / 2),
            ),
          });
          i++;
        } else if (
          lines[i].trim() !== "" &&
          /^\s{2,}\S/.test(lines[i]) &&
          !startsBlock(lines[i]) &&
          items.length > 0
        ) {
          items[items.length - 1].text += " " + lines[i].trim();
          i++;
        } else break;
      }
      out.push({ t: ordered ? "ol" : "ul", items });
      continue;
    }

    const buf: string[] = [];
    while (
      i < lines.length &&
      lines[i].trim() !== "" &&
      (buf.length === 0 || !startsBlock(lines[i]))
    )
      buf.push(lines[i++]);
    out.push({ t: "p", lines: buf });
  }
  return out;
}

const INLINE =
  /(`[^`\n]+`)|(\*\*[^*\n]+?\*\*|(?<!\w)__[^_\n]+?__(?!\w))|(\[(\d{1,2})\])|(\[([^\]\n]+)\]\(([^)\s]+)\))|(\*[^*\s][^*\n]*?\*|(?<!\w)_[^_\s][^_\n]*?_(?!\w))/g;

export type CiteProps = {
  onCite?: (n: number) => void;
  citeValid?: (n: number) => boolean;
};

function inline(text: string, cite: CiteProps, key = "i"): ReactNode[] {
  const out: ReactNode[] = [];
  let last = 0;
  let k = 0;
  const re = new RegExp(INLINE.source, "g");
  for (let m = re.exec(text); m; m = re.exec(text)) {
    if (m.index > last) out.push(text.slice(last, m.index));
    const id = `${key}-${k++}`;
    if (m[1]) {
      out.push(<code key={id}>{m[1].slice(1, -1)}</code>);
    } else if (m[2]) {
      out.push(<strong key={id}>{inline(m[2].slice(2, -2), cite, id)}</strong>);
    } else if (m[3]) {
      const n = Number(m[4]);
      if (cite.onCite && (!cite.citeValid || cite.citeValid(n))) {
        out.push(
          <button
            key={id}
            type="button"
            className="cite"
            onClick={() => cite.onCite?.(n)}
          >
            [{n}]
          </button>,
        );
      } else out.push(m[3]);
    } else if (m[5]) {
      out.push(
        <span key={id} className="md-link" title={m[7]}>
          {m[6]}
        </span>,
      );
    } else if (m[8]) {
      out.push(<em key={id}>{inline(m[8].slice(1, -1), cite, id)}</em>);
    }
    last = m.index + m[0].length;
  }
  if (last < text.length) out.push(text.slice(last));
  return out;
}

export function Markdown({
  text,
  className,
  onCite,
  citeValid,
}: { text: string; className?: string } & CiteProps) {
  const cite = { onCite, citeValid };
  const blocks = parseBlocks(text);
  return (
    <div className={`md${className ? ` ${className}` : ""}`}>
      {blocks.map((b, bi) => {
        const key = `b${bi}`;
        switch (b.t) {
          case "h": {
            const Tag = (["h3", "h3", "h4", "h5"] as const)[b.level - 1];
            return <Tag key={key}>{inline(b.text, cite, key)}</Tag>;
          }
          case "p":
            return (
              <p key={key}>
                {b.lines.map((l, li) => (
                  <span key={li}>
                    {li > 0 && <br />}
                    {inline(l, cite, `${key}-${li}`)}
                  </span>
                ))}
              </p>
            );
          case "ul":
          case "ol": {
            const List = b.t;
            return (
              <List key={key}>
                {b.items.map((it, ii) => (
                  <li
                    key={ii}
                    className={it.depth > 0 ? `d${it.depth}` : undefined}
                  >
                    {inline(it.text, cite, `${key}-${ii}`)}
                  </li>
                ))}
              </List>
            );
          }
          case "code":
            return (
              <pre key={key}>
                <code>{b.text}</code>
              </pre>
            );
          case "quote":
            return (
              <blockquote key={key}>
                {b.lines.map((l, li) => (
                  <span key={li}>
                    {li > 0 && <br />}
                    {inline(l, cite, `${key}-${li}`)}
                  </span>
                ))}
              </blockquote>
            );
          case "hr":
            return <hr key={key} />;
          case "chips":
            return (
              <div key={key} className="md-chips">
                <span className="md-chips-label">{b.label}</span>
                {b.items.map((c, ci) => (
                  <span key={ci} className="md-chip">
                    {c}
                  </span>
                ))}
              </div>
            );
          case "labeled":
            return (
              <div key={key} className="md-labeled">
                <span className="md-chips-label">{b.label}</span>
                <ul>
                  {b.items.map((c, ci) => (
                    <li key={ci}>{inline(c, cite, `${key}-${ci}`)}</li>
                  ))}
                </ul>
              </div>
            );
        }
      })}
    </div>
  );
}
