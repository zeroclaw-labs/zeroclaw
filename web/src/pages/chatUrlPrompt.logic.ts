/** Query parameter that carries a prompt into the chat message box. */
export const URL_PROMPT_PARAM = 'q';

/**
 * Separate a prompt carried in the page URL (`/agent/<alias>?q=…`) from the
 * rest of the query string.
 *
 * `search` is the query string without the parameter, so the caller can drop
 * it from the address bar once the prompt is in the message box and a reload
 * does not put the text back. A blank value is no prompt, and is still dropped.
 */
export function splitUrlPrompt(search: string): { prompt: string | null; search: string } {
  const params = new URLSearchParams(search);
  const value = params.get(URL_PROMPT_PARAM);
  if (value === null) return { prompt: null, search };
  params.delete(URL_PROMPT_PARAM);
  const rest = params.toString();
  // Line breaks as a textarea reports them, so the prompt still matches the
  // box's text after the operator edits it.
  const prompt = value.replace(/\r\n?/g, '\n');
  return { prompt: prompt.trim() ? prompt : null, search: rest ? `?${rest}` : '' };
}

/** Read a chat link from the router and resolve its URL after it is handled. */
export function readChatUrl(pathname: string, search: string) {
  const route = /^(\/agent\/[^/]+)(\/new)?\/*$/i.exec(pathname);
  if (!route) return null;
  const fresh = route[2] !== undefined;
  const { prompt, search: remainingSearch } = splitUrlPrompt(search);
  if (!fresh && remainingSearch === search) return null;
  return { fresh, prompt, pathname: fresh ? route[1]! : pathname, search: remainingSearch };
}

/**
 * Prompts that links have put in a conversation's message box and that have
 * not been sent yet, by draft key. While the box still contains one of them,
 * dictation's silence timeout does not send it: the prompt waits for the
 * operator's own Enter or Send.
 *
 * The hold is on the text, not on the box, so it holds however the text gets
 * back into the box (undo, a late write to the draft), and lifts once the
 * operator has deleted or rewritten it. It is released only by a send that
 * carries the prompt, which dictation's timeout never does.
 * The map lives as long as the page, as the drafts do. Each conversation's
 * hold is its own.
 */
const heldPrompts = new Map<string, string[]>();

export function holdForExplicitSend(draftKey: string, prompt: string): void {
  // Held without its outer whitespace, which a send trims anyway: deleting a
  // leading space does not change what would be sent.
  const held = prompt.trim();
  if (!held) return;
  heldPrompts.set(draftKey, [...(heldPrompts.get(draftKey) ?? []), held]);
}

/** Release the prompts that `sent`, a message the operator sent, carried. */
export function releaseExplicitSend(draftKey: string, sent: string): void {
  const left = (heldPrompts.get(draftKey) ?? []).filter((prompt) => !sent.includes(prompt));
  if (left.length) heldPrompts.set(draftKey, left);
  else heldPrompts.delete(draftKey);
}

/** Whether `text`, the conversation's box, still holds a prompt from a link. */
export function awaitsExplicitSend(draftKey: string, text: string): boolean {
  return (heldPrompts.get(draftKey) ?? []).some((prompt) => text.includes(prompt));
}
