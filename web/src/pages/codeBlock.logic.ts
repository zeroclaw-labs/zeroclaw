import { isValidElement, type ReactNode } from 'react';

/**
 * Extract the plain text of a rendered fenced code block so it can be
 * copied without the surrounding Markdown fences. Indentation and line
 * breaks are preserved; a single trailing newline (which react-markdown
 * appends to fenced code) is dropped.
 */
export function codeTextFromChildren(children: ReactNode): string {
  const text = collectText(children);
  return text.endsWith('\n') ? text.slice(0, -1) : text;
}

function collectText(node: ReactNode): string {
  if (node === null || node === undefined || typeof node === 'boolean') {
    return '';
  }
  if (typeof node === 'string' || typeof node === 'number') {
    return String(node);
  }
  if (Array.isArray(node)) {
    return node.map(collectText).join('');
  }
  if (isValidElement<{ children?: ReactNode }>(node)) {
    return collectText(node.props.children);
  }
  return '';
}
