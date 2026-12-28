// #100: Object.defineProperties on a Proxy defines each property through the
// Proxy (it used to panic with "checked to be an object").

var target = {};
var proxy = new Proxy(target, {});
var result = Object.defineProperties(proxy, {
    a: {value: 1},
    b: {value: 2, enumerable: true},
});
assert.sameValue(result, proxy, "returns the proxy");
assert.sameValue(target.a, 1, "a is defined on the target");
assert.sameValue(target.b, 2, "b is defined on the target");
assert.sameValue(
    Object.getOwnPropertyDescriptor(target, "a").enumerable,
    false,
    "a defaults to non-enumerable"
);
assert.sameValue(
    Object.getOwnPropertyDescriptor(target, "b").enumerable,
    true,
    "b keeps its enumerable flag"
);

var keys = [];
var trapped = new Proxy({}, {
    defineProperty: function (target, key, desc) {
        keys.push(key + desc.value);
        Object.defineProperty(target, key, desc);
        return true;
    },
});
Object.defineProperties(trapped, {x: {value: 1}, y: {value: 2}});
assert.sameValue(keys.join(","), "x1,y2", "defineProperty trap runs in key order");
assert.sameValue(trapped.y, 2, "the trap defines the property");

var rejecting = new Proxy({}, {
    defineProperty: function () {
        return false;
    },
});
assert.throws(TypeError, function () {
    Object.defineProperties(rejecting, {x: {value: 1}});
});
