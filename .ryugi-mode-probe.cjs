'use strict';
const fs = require('node:fs');
const M = parseInt('111', 8);
console.log('runtime', process.version, process.platform, process.arch, 'execMode', fs.statSync(process.execPath).mode & M);
for (const p of [
  process.execPath,
  `${process.env.SystemRoot}\\Windows\\Notepad.exe`,
  `${process.env.SystemRoot}\\System32\\cmd.exe`,
]) {
  try {
    const s = fs.statSync(p);
    console.log(p, 'file=' + s.isFile(), 'exec=' + ((s.mode & M) !== 0));
  } catch (e) {
    console.log(p, 'ERR', e.code);
  }
}
const cache = `${process.env.XDG_CACHE_HOME || require('node:path').join(require('node:os').homedir(), '.cache')}\\ryugi\\hook`;
console.log('hookCache', cache, fs.existsSync(cache));