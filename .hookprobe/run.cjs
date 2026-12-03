const { spawnSync } = require('node:child_process');
const launcher = 'C:/Users/Administrator/.omp/plugins/cache/plugins/ryugi-dev___ryugi___1.105.8/skills/artifacts/app/ryugi.cjs';
const r = spawnSync(process.execPath, [launcher, 'hook-install'], { encoding: 'utf8', timeout: 60000 });
console.log(JSON.stringify({ status: r.status, signal: r.signal, stdout: r.stdout, stderr: r.stderr, error: r.error && String(r.error) }));