const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

const mode = (p) => {
  try {
    return fs.statSync(p).mode.toString(8);
  } catch (e) {
    return 'ERR ' + e.code;
  }
};

const self = path.resolve(__filename);
const system32 = path.join(os.homedir(), '..', 'Windows', 'System32', 'cmd.exe');
const nodeExe = process.execPath;

console.log('node', process.version);
console.log('script', mode(self), 'exec?', (fs.statSync(self).mode & 0o111) !== 0);
console.log('node.exe', mode(nodeExe), 'exec?', (fs.statSync(nodeExe).mode & 0o111) !== 0);
console.log('cmd.exe', mode(system32), 'exec?', (fs.statSync(system32).mode & 0o111) !== 0);