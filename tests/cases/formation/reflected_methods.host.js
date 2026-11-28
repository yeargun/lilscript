// The host calls the reflected instances' methods by name, and replaces a
// method on one instance, which the program's dynamic call then reaches.
(() => {
  globalThis.hostVisit = (counter) =>
    (counter.leap ? counter.leap() : 0) + counter.bump().bump().total();
  globalThis.hostTwice = (value) => value.twice();
  globalThis.hostReplace = (target) => {
    target.notify = (value) => { console.log("replaced " + value); };
  };
})();
