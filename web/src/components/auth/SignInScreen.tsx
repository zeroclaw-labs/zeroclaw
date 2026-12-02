import { useEffect, useState, type ReactNode } from "react";
import { getAdminPairCode } from "../../lib/api";
import type { OidcMethod } from "../../lib/authSession";
import { basePath } from "../../lib/basePath";
import { t } from "../../lib/i18n";
import type { SignInMethods, SignOutNotice } from "../../hooks/useAuth";
import { RelayNotice } from "./RelayNotice";

export function PairingDialog({
  onPair,
  children,
}: {
  onPair: (code: string) => Promise<void>;
  /** Rendered between the header and the pairing controls. */
  children?: ReactNode;
}) {
  const [code, setCode] = useState("");
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(false);
  const [displayCode, setDisplayCode] = useState<string | null>(null);
  const [codeLoading, setCodeLoading] = useState(true);

  // The browser knows the gateway's real host:port (it is talking to it), so it
  // can show the exact recovery command — including the alternate port that made
  // the config-default `get-paircode` miss the running instance (#5266).
  const gatewayPort = window.location.port;
  const cliRecoveryCommand = `zeroclaw gateway get-paircode --new${gatewayPort ? ` --port ${gatewayPort}` : ""}`;
  const [recoveryBeforeCommand, recoveryAfterCommand] = t("auth.signin.pairing_recovery").split("{command}");

  // Load pairing status and prefill any code the gateway returns. The current
  // public `/pair/code` endpoint never includes the code (see getAdminPairCode).
  useEffect(() => {
    let cancelled = false;
    getAdminPairCode()
      .then((data) => {
        if (!cancelled && data.pairing_code) {
          setDisplayCode(data.pairing_code);
          setCode(data.pairing_code); // auto-fill so user just clicks "Pair"
        }
      })
      .catch(() => {
        // Endpoint not reachable — user must check terminal / docker logs
      })
      .finally(() => {
        if (!cancelled) setCodeLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    setLoading(true);
    setError("");
    try {
      await onPair(code);
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : "Pairing failed");
    } finally {
      setLoading(false);
    }
  };

  return (
    <SignInFrame
      status={
        codeLoading
          ? t("auth.signin.pairing_status_checking")
          : displayCode
            ? t("auth.signin.pairing_status_ready")
            : t("auth.signin.pairing_status_host")
      }
    >
      {children}

      {/* Pairing-code admin routes require the owner-only gateway admin token,
          which the browser does not have. Show the host CLI recovery command
          directly instead of a Generate button that cannot succeed. */}
      {!codeLoading && !displayCode && (
        <div
          className="mb-6 p-4 rounded-2xl border text-center text-sm"
          style={{
            background: "var(--pc-bg-elevated)",
            borderColor: "var(--pc-border)",
            color: "var(--pc-text-muted)",
          }}
        >
          {recoveryBeforeCommand && <p className="mb-2">{recoveryBeforeCommand}</p>}
          <code
            className="block px-3 py-2 rounded-lg font-mono text-xs break-words select-all text-left"
            style={{
              background: "var(--pc-bg-code)",
              color: "var(--pc-text-primary)",
            }}
          >
            {cliRecoveryCommand}
          </code>
          {recoveryAfterCommand && <p className="mt-2">{recoveryAfterCommand}</p>}
        </div>
      )}

      {/* Show the pairing code when the gateway provides one. */}
      {!codeLoading && displayCode && (
        <div
          className="mb-6 p-4 rounded-2xl text-center border"
          style={{
            background: "var(--pc-accent-glow)",
            borderColor: "var(--pc-accent-dim)",
          }}
        >
          <div
            className="text-2xl font-mono font-bold tracking-widest break-all py-2"
            style={{ color: "var(--pc-text-primary)" }}
          >
            {displayCode}
          </div>
          <p
            className="text-xs mt-2"
            style={{ color: "var(--pc-text-muted)" }}
          >
            Enter this code below or on another device
          </p>
        </div>
      )}

      <form onSubmit={handleSubmit}>
        {/* Pairing codes are case-sensitive alphanumeric by default.
            Mobile keyboards auto-capitalise and autocorrect free
            text, which silently corrupts a typed or pasted code, so both
            are turned off here. */}
        <input
          type="text"
          value={code}
          onChange={(e) => setCode(e.target.value)}
          placeholder="pairing code"
          className="input-electric w-full px-4 py-4 text-center text-xl tracking-widest font-medium mb-4"
          maxLength={128}
          autoCapitalize="none"
          autoCorrect="off"
          spellCheck={false}
          autoFocus
        />
        {error && (
          <p
            aria-live="polite"
            className="text-sm mb-4 text-center animate-fade-in"
            style={{ color: "var(--color-status-error)" }}
          >
            {error}
          </p>
        )}
        <button
          type="submit"
          disabled={loading || code.length < 6}
          className="btn-electric w-full py-3.5 text-sm font-semibold tracking-wide"
        >
          {loading ? (
            <span className="flex items-center justify-center gap-2">
              <span className="h-4 w-4 border-2 border-white/30 border-t-white rounded-full animate-spin" />
              Pairing...
            </span>
          ) : (
            "Pair"
          )}
        </button>
      </form>
    </SignInFrame>
  );
}

/** The sign-in card: logo, title and a status line above `children`. */
function SignInFrame({ status, children }: { status: ReactNode; children: ReactNode }) {
  return (
    <div
      className="min-h-screen flex items-center justify-center"
      style={{ background: "var(--pc-bg-base)" }}
    >
      <div className="relative surface-panel p-8 w-full max-w-md animate-fade-in-scale">
        <div className="text-center mb-8">
          <img
            src={`${basePath}/_app/logo.png`}
            alt="ZeroClaw"
            className="h-20 w-20 rounded-2xl object-cover mx-auto mb-4 animate-float"
            onError={(e) => {
              e.currentTarget.style.display = "none";
            }}
          />
          <h1 className="text-2xl font-bold mb-2 text-gradient-blue">
            ZeroClaw
          </h1>
          <p className="text-sm" style={{ color: "var(--pc-text-muted)" }}>
            {status}
          </p>
        </div>
        {children}
      </div>
    </div>
  );
}

export interface SignInScreenProps {
  onPair: (code: string) => Promise<void>;
  /** Sign-in providers to offer; empty when sign-in is off or in the desktop app. */
  providers: OidcMethod[];
  onSignIn: (alias: string) => void;
  /** Why a signed-in session ended, if one did. */
  notice: SignOutNotice | null;
  /** The dashboard is reached through a relay that can read the session. */
  viaRelay?: boolean;
  /** Whether the gateway has said how to sign in. Until it has, no pairing form. */
  methods?: SignInMethods;
  /** Ask the gateway again, after it didn't answer. */
  onRetryMethods?: () => void;
}

/**
 * The sign-in screen: provider buttons when dashboard sign-in is configured,
 * then the pairing form. With no providers and no notice it is exactly the
 * pairing dialog, so installs without sign-in see no change. Through a relay
 * it offers sign-in alone: the gateway refuses pairing there, because the
 * relay would see the code. Until the gateway has said how to sign in, it
 * offers neither: only that answer says whether a relay carries the page.
 */
export function SignInScreen({
  onPair,
  providers,
  onSignIn,
  notice,
  viaRelay = false,
  methods = "known",
  onRetryMethods,
}: SignInScreenProps) {
  if (methods !== "known") {
    return (
      <SignInFrame
        status={t(methods === "failed" ? "auth.methods.failed" : "auth.methods.checking")}
      >
        {viaRelay && <RelayNotice />}
        {notice && <SignOutNoticeMessage notice={notice} />}
        {methods === "failed" && (
          <button
            type="button"
            data-methods-retry=""
            onClick={onRetryMethods}
            className="btn-electric w-full py-3.5 text-sm font-semibold tracking-wide"
          >
            {t("auth.methods.retry")}
          </button>
        )}
      </SignInFrame>
    );
  }
  if (viaRelay) {
    return (
      <SignInFrame status={t("auth.relay.sign_in")}>
        <RelayNotice />
        {notice && <SignOutNoticeMessage notice={notice} />}
        {providers.length > 0 ? (
          <ProviderButtons providers={providers} onSignIn={onSignIn} orPair={false} />
        ) : (
          <p
            role="status"
            data-relay-no-sign-in=""
            className="p-3 rounded-2xl border text-sm text-center"
            style={{
              background: "var(--pc-bg-elevated)",
              borderColor: "var(--pc-border)",
              color: "var(--pc-text-muted)",
            }}
          >
            {t("auth.relay.no_sign_in")}
          </p>
        )}
      </SignInFrame>
    );
  }
  if (providers.length === 0 && !notice) {
    return <PairingDialog onPair={onPair} />;
  }
  return (
    <PairingDialog onPair={onPair}>
      {notice && <SignOutNoticeMessage notice={notice} />}
      {providers.length > 0 && (
        <ProviderButtons providers={providers} onSignIn={onSignIn} />
      )}
    </PairingDialog>
  );
}

function SignOutNoticeMessage({ notice }: { notice: SignOutNotice }) {
  return (
    <p
      role="status"
      className="mb-6 p-3 rounded-2xl border text-sm text-center"
      style={{
        background: "var(--pc-bg-elevated)",
        borderColor: "var(--pc-border)",
        color: "var(--pc-text-muted)",
      }}
    >
      {notice.kind === "signed-out"
        ? t("auth.signin.signed_out_note").replace("{provider}", notice.provider)
        : t("auth.signin.session_ended")}
    </p>
  );
}

function ProviderButtons({
  providers,
  onSignIn,
  orPair = true,
}: {
  providers: OidcMethod[];
  onSignIn: (alias: string) => void;
  /** End with the divider that leads into the pairing form below. */
  orPair?: boolean;
}) {
  // Sign-in leaves the page; keep a second click from starting another flow.
  const [starting, setStarting] = useState<string | null>(null);
  return (
    <div className="mb-6" data-signin-providers="">
      <div className="space-y-2">
        {providers.map((provider) => (
          <button
            key={provider.alias}
            type="button"
            data-signin-provider={provider.alias}
            disabled={starting !== null}
            onClick={() => {
              setStarting(provider.alias);
              onSignIn(provider.alias);
            }}
            className="btn-electric w-full py-3 text-sm font-semibold tracking-wide"
          >
            {starting === provider.alias ? (
              <span className="flex items-center justify-center gap-2">
                <span className="h-4 w-4 border-2 border-white/30 border-t-white rounded-full animate-spin" />
                {t("auth.signin.redirecting")}
              </span>
            ) : (
              t("auth.signin.with").replace("{provider}", provider.alias)
            )}
          </button>
        ))}
      </div>
      {orPair && (
        <div
          className="flex items-center gap-3 mt-6 text-xs"
          style={{ color: "var(--pc-text-muted)" }}
        >
          <span className="h-px flex-1" style={{ background: "var(--pc-border)" }} />
          <span>{t("auth.signin.or_pair")}</span>
          <span className="h-px flex-1" style={{ background: "var(--pc-border)" }} />
        </div>
      )}
    </div>
  );
}
