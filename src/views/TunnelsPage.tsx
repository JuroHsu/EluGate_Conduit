import { useMemo, useState } from "react";
import {
  api,
  destination,
  endpoint,
  errMsg,
  isActive,
  newTunnel,
  type Forward,
  type Status,
  type Tunnel,
  type TunnelView,
} from "../api";
import { useTunnelActions } from "../hooks";
import { useI18n } from "../i18n";
import { MessageDialog } from "../components/Modal";
import { StatusBadge } from "../components/StatusBadge";
import { TunnelDialog } from "./TunnelDialog";

type SortKey = "name" | "host" | "status";

/** 排序用：執行中／有問題的排前面 */
const STATUS_RANK: Record<Status, number> = {
  failed: 0,
  reconnecting: 1,
  waitingAuth: 2,
  connecting: 3,
  connected: 4,
  stopping: 5,
  disconnected: 6,
};

const collator = new Intl.Collator(undefined, { numeric: true, sensitivity: "base" });

/** 名稱、SSH 主機、本機入口與目的位址都可搜尋 */
function matches(v: TunnelView, q: string): boolean {
  const tn = v.tunnel;
  const text = [tn.name, tn.sshHost, ...tn.forwards.flatMap((f) => [endpoint(f), destination(f)])].join("\n").toLowerCase();
  return q
    .toLowerCase()
    .split(/\s+/)
    .filter(Boolean)
    .every((word) => text.includes(word));
}

export function TunnelsPage({ views, onShowLogs }: { views: TunnelView[] | null; onShowLogs: (id: string) => void }) {
  const { t, tx } = useI18n();
  const actions = useTunnelActions();
  const [editing, setEditing] = useState<Tunnel | null>(null);
  const [copied, setCopied] = useState<string | null>(null);
  const [query, setQuery] = useState("");
  const [sort, setSort] = useState<SortKey>("name");
  const [notice, setNotice] = useState<{ title: string; text: string } | null>(null);

  const shown = useMemo(() => {
    const list = (views ?? []).filter((v) => matches(v, query));
    const by = {
      name: (a: TunnelView, b: TunnelView) => collator.compare(a.tunnel.name, b.tunnel.name),
      host: (a: TunnelView, b: TunnelView) =>
        collator.compare(a.tunnel.sshHost, b.tunnel.sshHost) || collator.compare(a.tunnel.name, b.tunnel.name),
      status: (a: TunnelView, b: TunnelView) =>
        STATUS_RANK[a.runtime.status] - STATUS_RANK[b.runtime.status] || collator.compare(a.tunnel.name, b.tunnel.name),
    }[sort];
    return [...list].sort(by);
  }, [views, query, sort]);

  const exportAll = () =>
    api
      .exportTunnels()
      .then((path) => path && setNotice({ title: t("tunnels.export"), text: t("export.done", { path }) }))
      .catch((e) => actions.setError(errMsg(e)));

  const importFile = () =>
    api
      .importTunnels()
      .then((r) => r && setNotice({ title: t("tunnels.import"), text: t("import.done", { imported: r.imported, skipped: r.skipped }) }))
      .catch((e) => actions.setError(errMsg(e)));

  const copy = async (v: TunnelView, f: Forward, i: number) => {
    await navigator.clipboard.writeText(endpoint(f));
    setCopied(`${v.tunnel.id}:${i}`);
    setTimeout(() => setCopied(null), 1500);
  };

  const remove = (v: TunnelView) =>
    actions.setConfirm({
      title: t("delete.title"),
      message: t(isActive(v.runtime.status) ? "delete.running" : "delete.confirm", { name: v.tunnel.name }),
      confirmText: t("delete.button"),
      danger: true,
      onConfirm: () =>
        actions.guard(v.tunnel.id, () => api.deleteTunnel(v.tunnel.id).catch((e) => actions.setError(errMsg(e)))),
    });

  const anyActive = views?.some((v) => isActive(v.runtime.status));

  return (
    <div className="page">
      <header className="page-head">
        <div>
          <h1>{t("tunnels.title")}</h1>
          <p className="muted">{tx("tunnels.subtitle", { cmd: <code>ssh -N -L</code> })}</p>
        </div>
        <div className="row gap">
          <button onClick={importFile}>{t("tunnels.import")}</button>
          <button disabled={!views?.length} onClick={exportAll}>
            {t("tunnels.export")}
          </button>
          <button disabled={!anyActive} onClick={() => actions.stopAll(views)}>
            {t("tunnels.stopAll")}
          </button>
          <button className="primary" onClick={() => setEditing(newTunnel())}>
            {t("tunnels.add")}
          </button>
        </div>
      </header>

      {views && views.length === 0 && (
        <div className="empty">
          <div className="empty-title">{t("tunnels.emptyTitle")}</div>
          <p className="muted">
            {tx("tunnels.emptyText", {
              local: <code>127.0.0.1:16000</code>,
              host: <code>my_server</code>,
              dest: <code>127.0.0.1:80</code>,
            })}
          </p>
          <button className="primary" onClick={() => setEditing(newTunnel())}>
            {t("tunnels.createFirst")}
          </button>
        </div>
      )}

      {views && views.length > 0 && (
        <div className="row gap center toolbar">
          <input
            type="search"
            className="search"
            placeholder={t("tunnels.search")}
            aria-label={t("tunnels.search")}
            value={query}
            onChange={(e) => setQuery(e.target.value)}
          />
          <label className="row gap center muted small">
            {t("tunnels.sort")}
            <select value={sort} onChange={(e) => setSort(e.target.value as SortKey)}>
              <option value="name">{t("sort.name")}</option>
              <option value="host">{t("sort.host")}</option>
              <option value="status">{t("sort.status")}</option>
            </select>
          </label>
        </div>
      )}

      {views && views.length > 0 && shown.length === 0 && <div className="muted pad">{t("tunnels.noMatch")}</div>}

      {shown.length > 0 && (
        <div className="table-wrap">
          <table className="table">
            <thead>
              <tr>
                <th>{t("tunnels.colName")}</th>
                <th>{t("tunnels.colHost")}</th>
                <th>{t("tunnels.colLocal")}</th>
                <th>{t("tunnels.colDest")}</th>
                <th>{t("tunnels.colStatus")}</th>
                <th className="right">{t("tunnels.colActions")}</th>
              </tr>
            </thead>
            <tbody>
              {shown.map((v) => {
                const tn = v.tunnel;
                const s = v.runtime.status;
                const busy = actions.busy[tn.id] || s === "stopping";
                return (
                  <tr key={tn.id}>
                    <td>
                      <div className="strong">{tn.name}</div>
                      {v.pendingChanges && <div className="tag warn">{t("tunnels.pending")}</div>}
                    </td>
                    <td>
                      <code>{tn.sshHost}</code>
                    </td>
                    <td>
                      <div className="forward-list">
                        {tn.forwards.map((f, i) => (
                          <span key={i} className="nowrap">
                            <button className="link mono" title={t("tunnels.copyTitle")} onClick={() => copy(v, f, i)}>
                              {endpoint(f)}
                            </button>
                            {copied === `${tn.id}:${i}` && <span className="tag ok">{t("common.copied")}</span>}
                          </span>
                        ))}
                      </div>
                    </td>
                    <td className="mono">
                      <div className="forward-list">
                        {tn.forwards.map((f, i) => (
                          <span key={i}>{destination(f)}</span>
                        ))}
                      </div>
                    </td>
                    <td>
                      <StatusBadge runtime={v.runtime} />
                      {v.runtime.message && (s === "failed" || s === "reconnecting") && (
                        <div className="status-detail" title={v.runtime.message}>
                          {v.runtime.message}
                        </div>
                      )}
                      {s === "connected" && v.runtime.destCheck && !v.runtime.destCheck.ok && (
                        <div className="status-detail multiline" title={v.runtime.destCheck.message}>
                          {v.runtime.destCheck.message}
                        </div>
                      )}
                    </td>
                    <td className="right nowrap">
                      {v.pendingChanges && (
                        <button disabled={busy} onClick={() => actions.restart(v)}>
                          {t("tunnels.apply")}
                        </button>
                      )}
                      {isActive(s) ? (
                        <button disabled={busy} onClick={() => actions.disconnect(v)}>
                          {t("action.stop")}
                        </button>
                      ) : (
                        <button className="primary" disabled={busy} onClick={() => actions.connect(v)}>
                          {t("action.connect")}
                        </button>
                      )}
                      <RowMenu
                        label={t("menu.more")}
                        items={[
                          { label: t("menu.edit"), onClick: () => setEditing(tn) },
                          {
                            label: t("menu.duplicate"),
                            onClick: () => api.duplicateTunnel(tn.id).catch((e) => actions.setError(errMsg(e))),
                          },
                          {
                            label: t("menu.checkDest"),
                            disabled: s !== "connected",
                            onClick: () => api.checkDestination(tn.id),
                          },
                          { label: t("menu.logs"), onClick: () => onShowLogs(tn.id) },
                          { label: t("menu.delete"), danger: true, onClick: () => remove(v) },
                        ]}
                      />
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}

      {editing && (
        <TunnelDialog
          initial={editing}
          running={views?.find((v) => v.tunnel.id === editing.id && isActive(v.runtime.status)) != null}
          onClose={() => setEditing(null)}
        />
      )}
      {notice && (
        <MessageDialog title={notice.title} onClose={() => setNotice(null)}>
          {notice.text}
        </MessageDialog>
      )}
      {actions.ui}
    </div>
  );
}

function RowMenu({
  label,
  items,
}: {
  label: string;
  items: { label: string; onClick: () => void; danger?: boolean; disabled?: boolean }[];
}) {
  const [open, setOpen] = useState(false);
  return (
    <span className="menu-anchor">
      <button className="icon-btn" aria-label={label} aria-expanded={open} onClick={() => setOpen((o) => !o)}>
        ⋯
      </button>
      {open && (
        <>
          <div className="menu-backdrop" onClick={() => setOpen(false)} />
          <div className="menu" role="menu">
            {items.map((i) => (
              <button
                key={i.label}
                role="menuitem"
                className={i.danger ? "danger-text" : ""}
                disabled={i.disabled}
                onClick={() => {
                  setOpen(false);
                  i.onClick();
                }}
              >
                {i.label}
              </button>
            ))}
          </div>
        </>
      )}
    </span>
  );
}
