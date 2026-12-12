// 校验渲染后的页面内联脚本语法：node tools/check_page_js.js file1.html file2.html
const fs = require('fs');
let failed = false;
for (const file of process.argv.slice(2)) {
  const html = fs.readFileSync(file, 'utf8');
  const re = /<script>([\s\S]*?)<\/script>/g;
  let m;
  let i = 0;
  while ((m = re.exec(html))) {
    i++;
    try {
      new Function(m[1]);
      console.log(`${file} script#${i} OK`);
    } catch (e) {
      failed = true;
      console.log(`${file} script#${i} SYNTAX ERROR: ${e.message}`);
    }
  }
}
process.exit(failed ? 1 : 0);
