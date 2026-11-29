// probe-edsk.js — run on macOS with SIP disabled:
//   frida -n rapportd -l probe-edsk.js
//
// Extends the diagnostic one-liner in RPIDENTITY.md's PROBE section: that
// version only logs whether SecKeyCopyExternalRepresentation returns NULL
// (SEP-protected, as expected on most hardware) or data (a plain software
// key). This version additionally captures the raw bytes when they ARE
// returned, hex-encodes them, and writes {"edSK": "<hex>"} to
// ~/edsk-dump.json -- the exact shape rpidentity-to-json.py --from-self-dump
// already expects (see its --from-self-dump handling).
//
// Does nothing destructive: it only reads a value the process already
// computed and handed back from a successful (non-NULL) export call. If the
// key is SEP-protected, this prints the NULL case and writes nothing, same
// as the diagnostic-only version.

const copyExternal = Module.findExportByName('Security', 'SecKeyCopyExternalRepresentation');
const cfDataGetLength = new NativeFunction(
  Module.findExportByName('CoreFoundation', 'CFDataGetLength'),
  'long', ['pointer']
);
const cfDataGetBytePtr = new NativeFunction(
  Module.findExportByName('CoreFoundation', 'CFDataGetBytePtr'),
  'pointer', ['pointer']
);

let captured = false;

Interceptor.attach(copyExternal, {
  onLeave(ret) {
    if (ret.isNull()) {
      console.log('SecKeyCopyExternalRepresentation -> NULL (SEP-protected / non-exportable)');
      return;
    }
    if (captured) {
      console.log('SecKeyCopyExternalRepresentation -> data (already captured one; skipping)');
      return;
    }
    try {
      const len = cfDataGetLength(ret).toNumber();
      const ptr = cfDataGetBytePtr(ret);
      const bytes = ptr.readByteArray(len);
      const hex = Array.from(new Uint8Array(bytes)).map(b => b.toString(16).padStart(2, '0')).join('');
      console.log(`SecKeyCopyExternalRepresentation -> data, ${len} bytes (SOFTWARE key, exportable!)`);
      const path = `${Process.getCurrentDir ? Process.getCurrentDir() : '.'}/edsk-dump.json`;
      const out = `{"edSK": "${hex}"}`;
      const file = new File('edsk-dump.json', 'w');
      file.write(out);
      file.close();
      console.log('Wrote edsk-dump.json in the current directory. Feed it to:');
      console.log('  python3 macos/rpidentity-to-json.py --from-self-dump edsk-dump.json --dump rp-dump.json -o rpidentity.json');
      captured = true;
    } catch (e) {
      console.log('Captured non-NULL data but failed to read/encode it:', e);
    }
  }
});

console.log('Attached. Waiting for rapportd to call SecKeyCopyExternalRepresentation...');
console.log('(trigger it the same way you triggered the diagnostic-only probe, e.g. toggling Handoff off/on)');
