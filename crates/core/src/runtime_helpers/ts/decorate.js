// TypeScript legacy decorator application (`experimentalDecorators`).
// Applies `decorators` right to left. For a class (`key` undefined) each
// decorator may return a replacement constructor; for a member each may
// return a replacement property descriptor, which is then defined on
// `target`.
function _decorate(decorators, target, key, desc) {
  var argc = arguments.length;
  var result =
    argc < 3 ? target : desc === null ? (desc = Object.getOwnPropertyDescriptor(target, key)) : desc;
  for (var i = decorators.length - 1; i >= 0; i--) {
    var d = decorators[i];
    if (d) {
      var r = argc < 3 ? d(result) : argc > 3 ? d(target, key, result) : d(target, key);
      if (r) result = r;
    }
  }
  if (argc > 3 && result) Object.defineProperty(target, key, result);
  return result;
}
module.exports = _decorate, module.exports.__esModule = true, module.exports["default"] = module.exports;
