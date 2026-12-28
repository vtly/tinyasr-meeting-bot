// Общие помощники для тестов DOM-логики Телемоста.
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { JSDOM } from 'jsdom';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const INIT_PATH = path.resolve(__dirname, '../../bot/capture-init.js');

// jsdom не вычисляет ::after, поэтому берём стиль из правил самого фикстура.
export function fixtureAfterStyle(element) {
  const style = element.ownerDocument.createElement('div').style;
  for (const sheet of element.ownerDocument.styleSheets) {
    for (const rule of sheet.cssRules) {
      const matches = (rule.selectorText ?? '')
        .split(',')
        .map((selector) => selector.trim())
        .some((selector) => selector.endsWith('::after') && element.matches(selector.slice(0, -'::after'.length)));
      if (!matches) continue;
      for (const property of rule.style) style.setProperty(property, rule.style.getPropertyValue(property));
    }
  }
  return {
    content: style.getPropertyValue('content'),
    borderTopStyle: style.getPropertyValue('border-top-style'),
    borderTopWidth: style.getPropertyValue('border-top-width'),
    borderTopColor: style.getPropertyValue('border-top-color'),
  };
}

export function loadFixture(name) {
  const html = fs.readFileSync(path.join(__dirname, name), 'utf8');
  const dom = new JSDOM(html, { runScripts: 'outside-only', pretendToBeVisual: true });
  dom.window.__tmBotConfig = { testMode: true };
  dom.window.eval(fs.readFileSync(INIT_PATH, 'utf8'));
  return dom;
}

export function makeReader(dom, options = {}) {
  return dom.window.__tmBotExports.createRosterReader({
    afterStyle: fixtureAfterStyle,
    ...options,
  });
}
