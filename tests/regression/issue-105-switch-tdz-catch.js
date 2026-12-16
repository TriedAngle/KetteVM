// Issue #105: a TDZ ReferenceError thrown in a switch case must stay caught
// by the enclosing try even after minor collections move the bytecode.

function swtch(k) {
  switch (k & 3) {
    case 0:
      let a = 1;
      return a;
    case 1:
      try {
        return a;
      } catch (e) {
        return "TDZ";
      }
    default:
      return k;
  }
}

var tdz = 0;
var escaped = null;
try {
  for (var k = 0; k < 200000; k++) {
    if (swtch(k) === "TDZ") tdz++;
  }
} catch (e) {
  escaped = e;
}
assert.sameValue(escaped, null, "exception escaped the try: " + escaped);
assert.sameValue(tdz, 50000, "every case 1 call was caught");
