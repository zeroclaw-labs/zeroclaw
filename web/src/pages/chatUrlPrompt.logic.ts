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
  return { prompt: value.trim() ? value : null, search: rest ? `?${rest}` : '' };
}
