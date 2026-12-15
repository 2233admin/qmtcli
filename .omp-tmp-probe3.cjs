const fs = require('node:fs');
const path = require('node:path');
const os = require('os');

const root = path.join(os.homedir(), '.cache', 'ryugi', 'artifacts', '1.105.8', 'node_modules', 'ryugi-artifacts', 'dist');
const dirs = fs.readdirSync(root, { withFileTypes: true }).filter(e => e.isDirectory()).map(e => e.name);
console.log('dist dirs:', dirs);

function count(p) {
  let n = 0;
  const st = fs.statSync(p);
  if (st.isDirectory()) for (const e of fs.readdirSync(p)) n += count(path.join(p, e));
  else return 1;
  return n;
}

for (const d of dirs) {
  const p = path.join(root, d);
  console.log(d, 'entries:', count(p));
}

console.log('\n--- file vs symlink check ---');
for (const d of dirs) {
  const p = path.join(root, d);
  console.log(d, 'lstat isSymbolicLink:', fs.lstatSync(p).isSymbolicLink(), 'isDirectory:', fs.lstatSync(p).isDirectory());
}

console.log('\n--- fs.rmSync recursive on "viewer" (big) ---');
try { fs.rmSync(path.join(root, 'viewer'), { recursive: true, force: true, maxRetries: 3, retryDelay: 200 }); console.log('rmSync viewer: OK'); }
catch (e) { console.log('rmSync viewer failed:', e.code, e.message.split('\n')[0]); }
console.log('viewer exists now:', fs.existsSync(path.join(root, 'viewer')));