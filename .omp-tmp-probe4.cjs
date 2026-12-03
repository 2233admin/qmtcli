const fs = require('node:fs');
const path = require('node:path');
const os = require('os');
const { spawnSync } = require('node:child_process');

const ver = '1.105.8';
const root = path.join(os.homedir(), '.cache', 'ryugi', 'artifacts');
const pkg = path.join(root, ver, 'node_modules', 'ryugi-artifacts');
const backup = path.join(root, ver + '.bak-probe');

// fresh-ish state
fs.rmSync(backup, { recursive: true, force: true });

console.log('--- rename node_modules/ryugi-artifacts while its cli.cjs is running? ---');
// start a long-running child that loaded the package
const child = spawnSync(process.execPath, ['-e', 'setTimeout(()=>{},15000)'], { timeout: 1500 });
console.log('child done (timeout expected):', child.error ? child.error.code : 'ok');

fs.renameSync(pkg, backup);
console.log('rename while nothing running: OK, exists pkg:', fs.existsSync(pkg), 'backup:', fs.existsSync(backup));
fs.renameSync(backup, pkg);
console.log('renamed back:', fs.existsSync(pkg));

console.log('\n--- rmSync recursive, no maxRetries, on a tree with a locked file ---');
// find a file held open by this process, then try to rm the tree containing it
const lockedDir = path.join(root, ver, 'node_modules', 'ryugi-artifacts', 'dist', '__probe_locked__');
fs.mkdirSync(lockedDir, { recursive: true });
const lockedFile = path.join(lockedDir, 'held.txt');
const fd = fs.openSync(lockedFile, 'r+');
fs.writeSync(fd, 'x');
try {
  fs.rmSync(lockedDir, { recursive: true, force: true });
  console.log('rmSync removed dir even though file is open by this process: OK (win semantics)');
} catch (e) {
  console.log('rmSync failed:', e.code, e.message.split('\n')[0]);
}
fs.closeSync(fd);
console.log('locked dir exists after:', fs.existsSync(lockedDir));

console.log('\n--- fs.rmdirSync recursive option on win32 ---');
try {
  fs.rmdirSync(lockedDir, { recursive: true });
  console.log('rmdirSync recursive: OK');
} catch (e) {
  console.log('rmdirSync failed:', e.code, e.message.split('\n')[0]);
}

console.log('\n--- process.kill(pid, 0) probes ---');
for (const pid of [process.pid, 999999, 0, -1, 4]) {
  try { process.kill(pid, 0); console.log(pid, 'alive'); }
  catch (e) { console.log(pid, e.code, e.message.split('\n')[0]); }
}

console.log('\n--- process.kill on a real unrelated pid ---');
const sleeper = require('node:child_process').spawn(process.execPath, ['-e', 'setTimeout(()=>{},4000)'], { stdio: 'ignore' });
setTimeout(() => {
  try { process.kill(sleeper.pid, 0); console.log('sleeper alive:', sleeper.pid); } catch (e) { console.log('sleeper probe:', e.code); }
  sleeper.kill();
}, 300);