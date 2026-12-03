/* Throwaway probe: node -e reads its script from stdin, so -e with a path-ish arg
   was classified as a non-literal command. This file exists only to answer
   "what does hookBin() return on this win32 host" without waiting ~200 s per node start. */
'use strict';
const { spawnSync } = require('node:child_process');
const launcher = process.argv[2];
const hook = spawnSync(process.execPath, ['-p', `require(${JSON.stringify(launcher)})`], { encoding: 'utf8' });
console.log(hook.stdout.trim(), hook.stderr.trim());

const out = spawnSync(
  process.execPath,
  ['-p', `require('node:child_process').execFileSync('cargo',['metadata','--no-deps','--format-version','1','--manifest-path',${JSON.stringify(
    launcher.replace(/[\\/]skills[\\/]artifacts[\\/]app[\\/]ryugi\.cjs$/, '[\\/]hook[\\/]Cargo.toml'),
  )}],{encoding:'utf8'})`],
  { encoding: 'utf8' },
);
console.log(out.stdout.slice(0, 400), out.stderr.slice(0, 400));