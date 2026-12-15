const os = require('node:os');
const path = require('node:path');
const fs = require('node:fs');

const versions = ['1.105.8'];
const home = os.homedir();

for (const v of versions) {
  const root = path.join(home, '.cache', 'ryugi', 'artifacts', v, 'node_modules', 'ryugi-artifacts');
  console.log('==', v, fs.existsSync(root) ? 'installed' : 'MISSING');
  if (!fs.existsSync(root)) continue;
  const dist = path.join(root, 'dist');
  for (const f of fs.readdirSync(dist)) {
    const st = fs.statSync(path.join(dist, f));
    console.log('   ', f, st.size);
  }
}

// resolve launcher + hook binaries
const launcher = path.join(home, '.cache', 'ryugi', 'launcher');
console.log('launcher dir:', fs.existsSync(launcher) ? fs.readdirSync(launcher) : 'MISSING');

const hookDir = path.join(home, '.cache', 'ryugi', 'hook');
console.log('hook dir:', fs.existsSync(hookDir) ? fs.readdirSync(hookDir) : 'MISSING');

const latest = path.join(home, '.cache', 'ryugi', 'artifacts', 'latest.json');
console.log('latest.json:', fs.existsSync(latest) ? fs.readFileSync(latest, 'utf8') : 'MISSING');

console.log('process.execPath:', process.execPath);
console.log('argv:', process.argv);