const fs = require('node:fs');
const path = require('node:path');
const os = require('os');

function walk(dir, depth = 0, out = []) {
  if (depth > 2) return out;
  let entries = [];
  try { entries = fs.readdirSync(dir, { withFileTypes: true }); } catch (e) { return out; }
  for (const e of entries) {
    const p = path.join(dir, e.name);
    if (e.isDirectory()) { out.push([p, 'dir']); walk(p, depth + 1, out); }
    else out.push([p, fs.statSync(p).size]);
  }
  return out;
}

const root = path.join(os.homedir(), '.cache', 'ryugi', 'artifacts', '1.105.8', 'node_modules', 'ryugi-artifacts', 'dist');
for (const [p, s] of walk(root)) console.log(p, s);

console.log('\n--- rmdir ===');
try { fs.rmdirSync(path.join(root, 'viewer')); console.log('rmdir on dir with entries: OK'); }
catch (e) { console.log('rmdir failed:', e.code, e.message.split('\n')[0]); }

console.log('\n--- rmSync recursive on dir with entries ===');
try { fs.rmSync(path.join(root, 'runtime'), { recursive: true, force: true }); console.log('rmSync recursive: OK'); }
catch (e) { console.log('rmSync failed:', e.code, e.message.split('\n')[0]); }

console.log('\n--- after ---');
for (const [p, s] of walk(root)) console.log(p, s);