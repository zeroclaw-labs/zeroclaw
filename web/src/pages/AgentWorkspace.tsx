import { useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { Link } from 'react-router-dom';
import { Bot, Pencil, Plus } from 'lucide-react';
import { AgentProvider } from '@/contexts/AgentContext';
import { useAvailableAgents, useNavAccess, useOidcSession } from '@/hooks/useNavAccess';
import { getToken } from '@/lib/auth';
import { newSessionId } from '@/lib/chatSessions';
import { t } from '@/lib/i18n';
import { AgentChatInner } from './AgentChat';
import AgentProfile from './AgentProfile';
import { conversation, visibleRoster, workspaceScope } from './agentWorkspace.logic';

interface Props {
  initialAlias?: string;
  settings?: (alias: string) => ReactNode;
  creation?: ReactNode;
}

export default function AgentWorkspace(props: Props) {
  // A refreshed cookie with the same principal must not disconnect live chats.
  const signedIn = useOidcSession();
  const provider = signedIn?.provider;
  const principal = signedIn?.principal_id;
  const operator = signedIn?.features.operator_pages;
  const core = signedIn?.features.core_sessions;
  const session = useMemo(() => provider && principal ? {
    provider, principal_id: principal, features: { operator_pages: !!operator, core_sessions: core },
  } : null, [provider, principal, operator, core]);
  const token = getToken();
  const [identity, setIdentity] = useState<{
    session: typeof session; token: typeof token; scope: string | null;
  }>();
  useEffect(() => {
    let current = true;
    workspaceScope(session, token).catch(() => null).then(scope => {
      if (current) setIdentity({ session, token, scope });
    });
    return () => { current = false; };
  }, [session, token]);
  if (!identity || identity.session !== session || identity.token !== token) return null;
  return <Workspace key={identity.scope} {...props} scope={identity.scope} />;
}

function Workspace({ scope, initialAlias, settings, creation }: Props & { scope: string | null }) {
  const { agents, error, retry, loading } = useAvailableAgents(true);
  const { operatorPages } = useNavAccess();
  const aliases = visibleRoster(agents);
  const [selected, select] = useState(initialAlias);
  const active = selected && aliases.includes(selected) ? selected : aliases[0];
  const [visited, setVisited] = useState<string[]>([]);
  const [editing, edit] = useState(false);

  useEffect(() => {
    window.addEventListener('focus', retry);
    return () => window.removeEventListener('focus', retry);
  }, [retry]);
  useEffect(() => {
    const allowed = visibleRoster(agents);
    setVisited(prev => Array.from(new Set([...prev, ...(active ? [active] : [])]))
      .filter(alias => allowed.includes(alias)));
  }, [agents, active]);
  useEffect(() => edit(false), [active]);

  return (
    <div className="flex h-full min-h-0 flex-col bg-pc-base text-sm text-pc-text md:flex-row">
      <nav aria-label={t('nav.agents')} className="flex shrink-0 gap-1 overflow-auto border-b border-pc-border bg-pc-surface p-2 md:w-48 md:flex-col md:border-b-0 md:border-e">
        <h2 className="hidden p-3 text-xs uppercase tracking-widest text-pc-text-muted md:block">{t('nav.agents')}</h2>
        {aliases.map(alias => (
          <button key={alias} type="button" aria-pressed={active === alias} onClick={() => select(alias)}
            className="flex shrink-0 items-center gap-2 rounded-lg p-3 hover:bg-pc-accent/5 aria-pressed:bg-pc-accent/15 aria-pressed:text-pc-accent">
            <Bot size={18} /><span className="truncate">{alias}</span>
          </button>
        ))}
        {operatorPages && (creation ?? (
          <Link to="/agents" className="flex shrink-0 items-center justify-center gap-1 rounded-lg bg-pc-accent px-3 py-2 text-pc-base md:mt-3">
            <Plus size={15} />{t('agents_list.new_agent')}
          </Link>
        ))}
      </nav>
      <section className="flex min-h-0 min-w-0 flex-1 flex-col">
        {error && <div role="alert" className="p-4">{error} <button onClick={retry}>{t('common.retry')}</button></div>}
        {!active && !error && <p className="m-auto p-6">{t(loading ? 'common.loading' : 'agents_list.available_empty')}</p>}
        {active && settings?.(active)}
        {aliases.filter(alias => active === alias || visited.includes(alias)).map(alias => (
          <div key={alias} hidden={active !== alias} className="min-h-0 flex-1">
            <h2 className="flex h-12 items-center gap-2 border-b border-pc-border px-4 font-semibold">
              <Bot className="text-pc-accent" size={18} />{alias}
              {operatorPages && <button className="ms-auto p-2" aria-label={t('agentWorkspace.edit')} onClick={() => edit(true)}>
                <Pencil size={16} />
              </button>}
            </h2>
            <div className="h-[calc(100%-3rem)]">
              <Conversation alias={alias} scope={scope} />
            </div>
          </div>
        ))}
      </section>
      {operatorPages && active && <AgentProfile key={active} alias={active} editing={editing} edit={edit} />}
    </div>
  );
}

function Conversation({ alias, scope }: { alias: string; scope: string | null }) {
  const id = useRef<string | null>(null);
  if (!id.current) id.current = conversation(scope, alias, newSessionId);
  return (
    <AgentProvider agentAlias={alias} initialSessionId={id.current}>
      <AgentChatInner agentAlias={alias} simplified />
    </AgentProvider>
  );
}
