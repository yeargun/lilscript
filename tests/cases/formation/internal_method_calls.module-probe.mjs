// Probe of tests/cases/formation/internal_method_calls.lil: the exported
// functions and the prototype methods agree, through a JavaScript subclass too.
export default function probe(m) {
  const { Vec, Vec3, lenSq, mid, sizes } = m;
  class Js extends Vec3 {}
  const a = mid(new Vec(1, 2), new Js(3, 4, 5));
  console.log([
    a.x, a.y, lenSq(a), lenSq(new Js(1, 1, 9)), sizes(a, new Js(1, 2, 3)),
    new Vec3(1, 2, 3).size(), Vec.prototype.dot.length, Object.keys(Vec.prototype).length,
    a instanceof Vec, Vec.prototype.add.call(new Vec(1, 1), new Vec(2, 2)).x,
  ].join(":"));
}
