// Why a session could not go on, or could not start: the hub's window after the video window gave up (15 s without
// the link, apps/client/src/link.rs). The reason's headline is the code's words in errors.ts; the rest is here.
import { errorText } from "./errors";
import { words } from "./i18n";
import { Dialog } from "./ui";

/** The codes the video window ends with when the link is gone: `code|lost` (mid-session) or `code|connect` (first). */
export const LINK_CODES = ["err_host_unreachable", "err_server_unreachable", "err_host_offline"] as const;
export type LinkCode = (typeof LINK_CODES)[number];

export function linkProblem(error: string | undefined): { code: LinkCode; lost: boolean } | null {
  if (!error) return null;
  const [code, when] = error.split("|");
  return (LINK_CODES as readonly string[]).includes(code) ? { code: code as LinkCode, lost: when !== "connect" } : null;
}

const W = words(
  {
    lostTitle: (m: string) => `Connection to ${m} lost`,
    connectTitle: (m: string) => `Could not connect to ${m}`,
    ok: "OK",
    err_host_unreachable: {
      why: (m: string) => `The Lumen server is reachable, but ${m} did not answer for 15 seconds.`,
      hint: (m: string) => `Check that WireGuard or Tailscale is connected on this computer and on ${m}.`,
    },
    err_server_unreachable: {
      why: (_: string) => "The Lumen server did not answer for 15 seconds.",
      hint: (_: string) => "Check this computer's internet connection, then connect again.",
    },
    err_host_offline: {
      why: (m: string) => `The server does not see ${m}: it is off, restarting, or has lost its internet.`,
      hint: (_: string) => "When it is back online, the card says so — connect again.",
    },
  },
  {
    lostTitle: (m: string) => `Связь с ${m} прервалась`,
    connectTitle: (m: string) => `Не удалось подключиться к ${m}`,
    ok: "ОК",
    err_host_unreachable: {
      why: (m: string) => `Сервер Lumen на связи, но ${m} не отвечает уже 15 секунд.`,
      hint: (m: string) => `Проверьте, что WireGuard или Tailscale подключён на этом компьютере и на ${m}.`,
    },
    err_server_unreachable: {
      why: (_: string) => "Сервер Lumen не отвечает уже 15 секунд.",
      hint: (_: string) => "Проверьте подключение этого компьютера к интернету и подключитесь снова.",
    },
    err_host_offline: {
      why: (m: string) => `Сервер не видит ${m}: она выключена, перезагружается или потеряла интернет.`,
      hint: (_: string) => "Когда она снова будет в сети, карточка это покажет — подключитесь снова.",
    },
  },
);

export function LinkDialog({ machine, code, lost, onClose }: { machine: string; code: LinkCode; lost: boolean; onClose: () => void }) {
  const w = W();
  const t = w[code];
  return (
    <Dialog
      title={lost ? w.lostTitle(machine) : w.connectTitle(machine)}
      onClose={onClose}
      footer={
        <button className="btn primary dialog-default" onClick={onClose}>
          {w.ok}
        </button>
      }
    >
      <p>
        <b>{errorText(code)}</b>
      </p>
      <p>{t.why(machine)}</p>
      <p>{t.hint(machine)}</p>
    </Dialog>
  );
}
