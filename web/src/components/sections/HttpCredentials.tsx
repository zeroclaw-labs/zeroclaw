import { type FormEvent, useEffect, useState } from "react";
import { Button } from "@/components/ui";
import { ApiError, ConfigApiCodes, HttpError, changeHttpCredential, listHttpCredentials, type HttpCredentialKind, type HttpCredentialRow } from "@/lib/api";
import { t } from "@/lib/i18n";

type Catalog = Awaited<ReturnType<typeof listHttpCredentials>>;

export default function HttpCredentials({ kind }: { kind: HttpCredentialKind }) {
  const [catalog, setCatalog] = useState<Catalog>();
  const [editing, setEditing] = useState<HttpCredentialRow | "new" | null>(null);
  const [removing, setRemoving] = useState<Pick<HttpCredentialRow, "name"> | null>(null);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState("");

  useEffect(() => {
    let active = true;
    void listHttpCredentials().then(
      (result) => { if (active) setCatalog(result); },
      () => { if (active) setMessage(t("http_credentials.load_failed")); },
    );
    return () => { active = false; };
  }, []);

  async function update(mutation: Parameters<typeof changeHttpCredential>[0]) {
    if (busy) return;
    setBusy(true);
    setMessage("");
    try {
      await changeHttpCredential(mutation);
      setMessage(t(mutation.operation === "delete" ? "plugin_tls.deleted" : "plugin_tls.saved"));
      try {
        setCatalog(await listHttpCredentials());
      } catch {
        setCatalog(undefined);
        setMessage(t("http_credentials.saved_refresh_failed"));
      }
    } catch (error) {
      if (error instanceof ApiError && error.envelope.code === ConfigApiCodes.configChangedExternally) {
        setCatalog(undefined);
        setEditing(null);
        setRemoving(null);
        setMessage(t("http_credentials.external_change"));
      } else if ((error instanceof ApiError || error instanceof HttpError) && error.status === 423) {
        setEditing(null);
        setRemoving(null);
        setMessage(t("http_credentials.environment_controlled"));
      } else if ((error instanceof ApiError || error instanceof HttpError) && error.status === 409) {
        setEditing(null);
        setRemoving(null);
        try {
          setCatalog(await listHttpCredentials());
          setMessage(t("http_credentials.conflict"));
        } catch {
          setCatalog(undefined);
          setMessage(t("http_credentials.load_failed"));
        }
      } else {
        setMessage(t("plugin_tls.failed"));
      }
    } finally {
      setBusy(false);
    }
  }

  function save(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!editing || busy) return;
    const form = event.currentTarget;
    const data = new FormData(form);
    const name = editing === "new" ? String(data.get("name")) : editing.name;
    const origin = String(data.get("origin"));
    const secret = String(data.get("secret"));
    const header = data.get("header");
    const auth = kind === "api_key"
      ? { kind, value: secret, header: header === "x_api_key" || header === "token" ? header : "bearer" } as const
      : { kind, username: String(data.get("username")), password: secret } as const;
    form.reset();
    setEditing(null);
    void update({ name, operation: editing === "new" ? "create" : "replace", credential: { origin, auth } });
  }

  const rows = catalog?.credentials.filter((row) => row.kind === kind) ?? [];
  const disabled = busy || !catalog?.encryption_enabled;
  const inputClass = "block w-full rounded-md border border-border bg-background px-3 py-2";
  return (
    <section className="space-y-4">
      <p className="text-sm">{t("http_credentials.hint")}</p>
      {message && <p role="status">{message}</p>}
      {!catalog && !message && <p>{t("plugin_tls.loading")}</p>}
      {catalog && !catalog.encryption_enabled && <p>{t("plugin_tls.encryption")}</p>}
      {catalog && rows.length === 0 && !catalog.unavailable_credentials?.length && <p>{t("http_credentials.empty")}</p>}
      {(catalog?.unavailable_credentials ?? []).map((name) => (
        <div key={`unavailable-${name}`} className="space-y-2 rounded-md border p-3">
          <p className="break-all font-medium">{name}</p>
          <p role="status" className="text-sm">{t("http_credentials.unavailable")}</p>
          <Button size="sm" variant="ghost" disabled={busy} onClick={() => { setEditing(null); setRemoving({ name }); }}>
            {t("plugin_tls.delete")}
          </Button>
        </div>
      ))}
      {rows.map((row) => (
        <div key={row.name} className="space-y-2 rounded-md border p-3">
          <p className="break-all font-medium">{row.name}</p>
          <p className="break-all text-sm">{row.origin} · {t("plugin_tls.configured")}</p>
          <div className="flex flex-wrap gap-2">
            <Button size="sm" variant="ghost" disabled={disabled} onClick={() => {
              void update({ name: row.name, operation: "replace", permissions: { expected_revision: row.revision, http_use_allowed: !row.http_use_allowed } });
            }}>
              {t(row.http_use_allowed ? "http_credentials.revoke" : "http_credentials.grant")}
            </Button>
            <Button size="sm" disabled={disabled} onClick={() => { setRemoving(null); setEditing(row); }}>
              {t("plugin_tls.replace")}
            </Button>
            <Button size="sm" variant="ghost" disabled={busy} onClick={() => { setEditing(null); setRemoving(row); }}>
              {t("plugin_tls.delete")}
            </Button>
          </div>
        </div>
      ))}
      <Button disabled={disabled} onClick={() => { setRemoving(null); setEditing("new"); }}>
        {t("http_credentials.add")}
      </Button>
      {editing && (
        <form key={editing === "new" ? "create" : editing.name} className="max-w-lg space-y-4" onSubmit={save}>
          <label className="block space-y-1">
            <span>{t("http_credentials.name")}</span>
            <input className={inputClass} name="name" required maxLength={64} pattern={"[A-Za-z0-9_\\-]+"} readOnly={editing !== "new"} defaultValue={editing === "new" ? "" : editing.name} />
          </label>
          <label className="block space-y-1">
            <span>{t("http_credentials.origin")}</span>
            <input className={inputClass} name="origin" type="url" required placeholder="https://api.example.com" defaultValue={editing === "new" ? "" : editing.origin} />
          </label>
          {kind === "api_key" && (
            <label className="block space-y-1">
              <span>{t("http_credentials.header")}</span>
              <select className={inputClass} name="header" defaultValue={editing === "new" ? "bearer" : editing.header ?? "bearer"}>
                <option value="bearer">Authorization: Bearer</option>
                <option value="x_api_key">X-API-Key</option>
                <option value="token">Authorization: Token</option>
              </select>
            </label>
          )}
          {kind === "user_password" && (
            <label className="block space-y-1">
              <span>{t("http_credentials.username")}</span>
              <input className={inputClass} name="username" autoComplete="off" required />
            </label>
          )}
          <label className="block space-y-1">
            <span>{t(kind === "api_key" ? "http_credentials.token" : "http_credentials.password")}</span>
            <input className={inputClass} name="secret" type="password" autoComplete="new-password" required />
          </label>
          <div className="flex flex-wrap gap-2">
            <Button type="submit" disabled={disabled}>{t(editing === "new" ? "http_credentials.add" : "plugin_tls.replace")}</Button>
            <Button type="button" variant="ghost" onClick={() => setEditing(null)}>{t("common.cancel")}</Button>
          </div>
        </form>
      )}
      {removing && (
        <div className="flex flex-wrap items-center gap-2">
          <span>{removing.name}</span>
          <Button disabled={busy} onClick={() => {
            setRemoving(null);
            void update({ name: removing.name, operation: "delete" });
          }}>{t("plugin_tls.delete")}</Button>
          <Button variant="ghost" onClick={() => setRemoving(null)}>{t("common.cancel")}</Button>
        </div>
      )}
    </section>
  );
}
