// EdgeKVM 控制界面测试共用的 HTML 解析夹具：剥离注释与惰性容器，返回带文档顺序的元素列表。
// 由 scripts/test_canvas_geom.mjs 与 scripts/test_canvas_geom_app.mjs 共同导入，
// 保证两处对真实 ui/index.html 的解析口径完全一致。

const INERT_TAGS = new Set(['template', 'script', 'style', 'textarea', 'title', 'noscript']);

/** 把 HTML 注释与惰性容器整段替换为等长空白（保留换行与字符偏移）。 */
export function maskInertHtml(html) {
  let out = '';
  let i = 0;
  while (i < html.length) {
    if (html.startsWith('<!--', i)) {
      const end = html.indexOf('-->', i + 4);
      const stop = end < 0 ? html.length : end + 3;
      for (let k = i; k < stop; k += 1) out += html[k] === '\n' ? '\n' : ' ';
      i = stop;
      continue;
    }
    const isOpenTag =
      html[i] === '<' && html[i + 1] !== '/' && html[i + 1] !== '!' && /[a-zA-Z]/.test(html[i + 1] || '');
    if (isOpenTag) {
      let j = i + 1;
      while (j < html.length && /[\w-]/.test(html[j])) j += 1;
      const tag = html.slice(i + 1, j).toLowerCase();
      let k = j;
      while (k < html.length && html[k] !== '>') k += 1;
      if (k < html.length && INERT_TAGS.has(tag)) {
        const closeRe = new RegExp(`</${tag}\\s*>`, 'i');
        const rest = html.slice(k + 1);
        const closeMatch = closeRe.exec(rest);
        const stop = closeMatch ? k + 1 + closeMatch.index + closeMatch[0].length : html.length;
        for (let q = i; q < stop; q += 1) out += html[q] === '\n' ? '\n' : ' ';
        i = stop;
        continue;
      }
    }
    out += html[i];
    i += 1;
  }
  return out;
}

/** 轻量 HTML 标签/属性解析器：返回带文档顺序的元素列表（tag、id、class、attrs、index）。 */
export function parseHtmlElements(html) {
  const elements = [];
  const tagRe = /<([a-zA-Z][\w-]*)((?:\s+[^\s=>\/]+(?:\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>]+))?)*)\s*\/?>/g;
  const text = maskInertHtml(html);
  let match;
  while ((match = tagRe.exec(text)) !== null) {
    const tag = match[1].toLowerCase();
    if (tag === '!doctype') continue;
    const attrs = {};
    const attrRe = /([^\s=]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+)))?/g;
    let am;
    while ((am = attrRe.exec(match[2])) !== null) {
      attrs[am[1].toLowerCase()] = am[2] ?? am[3] ?? am[4] ?? '';
    }
    elements.push({ tag, id: attrs.id || '', class: attrs.class || '', attrs, index: elements.length });
  }
  return elements;
}

/** 从真实 ui/index.html 解析出的 id -> 元素映射（惰性容器与注释中的 id 不会被收录）。 */
export function parseHtmlById(html) {
  return new Map(parseHtmlElements(html).filter((el) => el.id).map((el) => [el.id, el]));
}
