// probe-edsk.js - run on macOS with SIP disabled:
//   frida -n rapportd -l probe-edsk.js
//
// Diagnostic probe for RPIDENTITY.md: hooks SecKeyCopyExternalRepresentation
// and logs only whether the call returned NULL or non-NULL data (and its byte
// length). Never serializes or writes private key material to disk or stdout.

const copyExternal = Module.findExportByName('Security', 'SecKeyCopyExternalRepresentation');
const cfDataGetLength = new NativeFunction(
  Module.findExportByName('CoreFoundation', 'CFDataGetLength'),
  'long', ['pointer']
);

Interceptor.attach(copyExternal, {
  onLeave(ret) {
    if (ret.isNull()) {
      console.log('SecKeyCopyExternalRepresentation -> NULL (observed export returned no data)');
      return;
    }
    try {
      const len = cfDataGetLength(ret).toNumber();
      console.log(`SecKeyCopyExternalRepresentation -> non-NULL data (${len} bytes; raw bytes not logged or written)`);
    } catch (e) {
      console.log('SecKeyCopyExternalRepresentation -> non-NULL data (length unavailable):', e);
    }
  }
});

console.log('Attached. Waiting for rapportd to call SecKeyCopyExternalRepresentation...');
console.log('(trigger it e.g. by toggling Handoff off/on)');
