import { useContext } from 'react';
import { flushSync } from 'react-dom';
import { createRoot } from 'react-dom/client';
import { Button } from '../src/components/ui/Button';
import { PairingDialog } from '../src/components/auth/SignInScreen';
import { ThemeContext, ThemeProvider, type AccentColor, type ThemeContextValue } from '../src/contexts/ThemeContext';
import { colorThemes } from '../src/contexts/colorThemes';
import '../src/index.css';

const accentChoices: AccentColor[] = ['cyan', 'violet', 'emerald', 'amber', 'rose', 'blue'];
let applied!: ThemeContextValue;
let submissions = 0;
const pairs: string[] = [];
let finishPair!: () => void;
const pairing = new Promise<void>((resolve) => { finishPair = resolve; });
function Fixture() {
  applied = useContext(ThemeContext);
  return (
    <>
    <form onSubmit={(event) => { event.preventDefault(); submissions++; }}>
      <Button id="primary">Primary</Button>
      <Button id="submit" type="submit">Submit</Button>
      <Button id="disabled" type="submit" disabled>Disabled</Button>
    </form>
    <PairingDialog onPair={async (code) => { pairs.push(code); await pairing; }} />
    </>
  );
}

function luminance(color: string) {
  // Chromium's computed styles here are opaque rgb() colors.
  const match = /^rgb\((\d+),\s*(\d+),\s*(\d+)\)$/.exec(color);
  if (!match) throw new Error(`Unsupported computed color: ${color}`);
  const rgb = match.slice(1).map((component) => {
    const value = Number(component) / 255;
    return value <= 0.04045 ? value / 12.92 : ((value + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * rgb[0]! + 0.7152 * rgb[1]! + 0.0722 * rgb[2]!;
}

function ratio(background: string, foreground: string) {
  const lum = [luminance(background), luminance(foreground)].sort((a, b) => a - b);
  return (lum[1]! + 0.05) / (lum[0]! + 0.05);
}

async function run() {
  const results: { theme: string; accent: string; background: string; foreground: string; contrast: number }[] = [];
  const button = document.querySelector<HTMLButtonElement>('#primary')!;
  // Measure the settled state without sampling the interpolating color mid-transition.
  button.style.transition = 'none';
  for (const theme of colorThemes) {
    flushSync(() => applied.setTheme(theme.scheme));
    flushSync(() => applied.setColorTheme(theme.id));
    for (const accent of accentChoices) {
      flushSync(() => applied.setAccent(accent));
      if (applied.accent !== accent || applied.colorTheme !== theme.id) throw new Error('Theme selection not applied');
      const style = getComputedStyle(button);
      results.push({
        theme: theme.id,
        accent,
        background: style.backgroundColor,
        foreground: style.color,
        contrast: ratio(style.backgroundColor, style.color),
      });
    }
  }
  button.click();
  const ordinarySubmissions = submissions;
  document.querySelector<HTMLButtonElement>('#submit')!.click();
  const explicitSubmissions = submissions;
  document.querySelector<HTMLButtonElement>('#disabled')!.click();
  // The real pairing form owns its submit and pending state. The fixture gateway
  // supplies a synthetic code; onPair observes calls without contacting a gateway.
  const pairButton = document.querySelector<HTMLButtonElement>('form button[type="submit"]:not(#submit):not(#disabled)')!;
  const deadline = performance.now() + 3000;
  while (pairButton.disabled && performance.now() < deadline) {
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
  pairButton.click();
  await new Promise((resolve) => setTimeout(resolve, 0));
  const pairingPending = pairButton.disabled;
  pairButton.click();
  finishPair();
  await new Promise((resolve) => setTimeout(resolve, 0));
  await fetch('/__button-contrast-result', {
    method: 'POST',
    body: JSON.stringify({ results, ordinarySubmissions, explicitSubmissions, afterDisabled: submissions, pairs, pairingPending, pairingFinished: !pairButton.disabled }),
  });
}

// Avoid external font requests and persisted user data in the isolated fixture.
localStorage.setItem('zeroclaw-theme', JSON.stringify({
  theme: 'dark', accent: 'cyan', colorTheme: 'operator-dark',
  uiFont: 'system', monoFont: 'system', uiFontSize: 15, monoFontSize: 14,
}));
const root = createRoot(document.querySelector('#root')!);
flushSync(() => root.render(<ThemeProvider><Fixture /></ThemeProvider>));
setTimeout(() => void run().catch((error: unknown) => {
  void fetch('/__button-contrast-result', { method: 'POST', body: JSON.stringify({ error: String(error) }) });
}), 0);
