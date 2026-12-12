// 一次性脚本：从现有 PHP 页面提取 HTML 骨架到 rust/templates
// 运行时不再使用 PHP，本脚本仅用于迁移期。
const fs = require('fs');
const path = require('path');

const root = 'D:/IPTV';
const sourceDir = path.join(root, 'legacy-php');
const outDir = path.join(root, 'rust', 'templates');
fs.mkdirSync(outDir, { recursive: true });

for (const name of ['index', 'manage', 'available', 'deleted', 'proxy']) {
  const src = fs.readFileSync(path.join(sourceDir, `${name}.php`), 'utf8');
  const start = src.indexOf('<!DOCTYPE html>');
  if (start < 0) throw new Error(`no html in ${name}.php`);
  let html = src.slice(start);
  // 去掉 PHP 代码块，保留静态 HTML/CSS/JS
  html = html.replace(/<\?php[\s\S]*?\?>/g, '');
  fs.writeFileSync(path.join(outDir, `${name}.html`), html, 'utf8');
  console.log(`wrote ${name}.html (${html.length} bytes)`);
}
