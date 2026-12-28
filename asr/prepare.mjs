// Prepare the pinned component for Verba, or fetch the upstream archive
// for building the independent server from source (--runtime).
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { createHash } from 'node:crypto';
import { execFileSync } from 'node:child_process';

const here = path.dirname(fileURLToPath(import.meta.url));
const root = path.dirname(here);
const target = path.join(root, 'target');
const manifest = fs.readFileSync(path.join(here, 'manifest.json'), 'utf8').replace(/\r\n/g, '\n');
const pin = JSON.parse(manifest);
const hash = data => createHash('sha256').update(data).digest('hex');

function verified(file, sha256, bytes) {
  return fs.existsSync(file) && fs.statSync(file).size === bytes && hash(fs.readFileSync(file)) === sha256;
}

function prepare(file, url, sha256, bytes, cache) {
  if (verified(file, sha256, bytes)) return;
  fs.mkdirSync(path.dirname(file), {recursive:true});
  const tmp = file + '.' + process.pid + '.tmp';
  try {
    if (cache && verified(cache, sha256, bytes)) fs.copyFileSync(cache, tmp);
    else execFileSync('curl.exe', ['--proto','=https','--proto-redir','=https','--max-time','150','--retry','2','-fsSL',url,'-o',tmp], {windowsHide:true});
    if (!verified(tmp, sha256, bytes)) throw Error('Package checksum mismatch');
    fs.renameSync(tmp, file);
  } finally { fs.rmSync(tmp, {force:true}); }
}

if (process.argv.includes('--runtime')) {
  prepare(path.join(target, 'transcribe.tar.gz'),
    'https://github.com/handy-computer/transcribe.cpp/releases/download/v0.6.0/transcribe-native-0.6.0-windows-x86_64-cpu-vulkan.tar.gz',
    'd30604227513b5b6545544940806379b5d4e2349efd47265d4db6611cdab453f', 18044508);
} else {
  const dir = path.join(target, 'asr');
  const file = path.join(dir, pin.file);
  const cache = path.join(process.env.LOCALAPPDATA || '', 'QED-ASR', 'bin',pin.version,pin.sha256,pin.file);
  const repo = process.env.VERBA_PUBLISH_REPO || 'Laimusp/verba';
  prepare(file, 'https://github.com/' + repo + '/releases/download/asr-v' + pin.version + '/' + pin.file,
    pin.sha256, pin.bytes, cache);
  fs.writeFileSync(path.join(dir, 'manifest.json'), manifest);
  fs.writeFileSync(path.join(dir, 'SHA256SUMS'), pin.sha256 + '  ' + pin.file + '\n' + hash(manifest) + '  manifest.json\n');
}
