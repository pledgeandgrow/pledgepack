// TypeScript parameter decorator: wraps `decorator` so it receives the
// parameter's index.
function _decorateParam(index, decorator) {
  return function (target, key) {
    decorator(target, key, index);
  };
}
module.exports = _decorateParam, module.exports.__esModule = true, module.exports["default"] = module.exports;
