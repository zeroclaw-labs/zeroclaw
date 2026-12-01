const htmlFrameCsp =
  '<meta http-equiv="Content-Security-Policy" content="default-src \'none\'; script-src \'unsafe-inline\'; style-src \'unsafe-inline\'; img-src data: blob:; font-src data:; connect-src \'none\'; form-action \'none\'; object-src \'none\'; frame-src \'none\'; base-uri \'none\'">';

export function canvasHtmlDocument(content: string): string {
  // Install the policy before parsing user HTML. The HTML parser preserves body
  // attributes and literal tag text (e.g. inside <textarea> or scripts) and
  // closes <head> automatically for fragments or full documents.
  return `<!DOCTYPE html><html><head>${htmlFrameCsp}${content}`;
}
