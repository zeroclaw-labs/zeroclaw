export function workspaceDownload(path: string, bytes: Uint8Array<ArrayBuffer>) {
  // The gateway classifies any valid UTF-8 as text, including some PDFs.
  // Sniff only for the native viewer, not as a substitute for PDF parsing.
  const ascii = new TextDecoder('latin1');
  const pdf = /\.pdf$/i.test(path) &&
    /^%PDF-(?:1\.[0-7]|2\.0)[\r\n]/.test(ascii.decode(bytes.subarray(0, 10))) &&
    /startxref\s+\d+\s+%%EOF\s*$/.test(ascii.decode(bytes.subarray(-1024)));
  const name = path.split('/').pop()?.replace(/[\\:*?"<>|\u0000-\u001f\u007f\u202a-\u202e\u2066-\u2069]/g, '_');
  return {
    name: name && name !== '.' && name !== '..' ? name : 'download',
    pdf,
    // Only a PDF gets a navigable link. HTML, SVG, and other types download as bytes.
    blob: new Blob([bytes], { type: pdf ? 'application/pdf' : 'application/octet-stream' }),
  };
}
