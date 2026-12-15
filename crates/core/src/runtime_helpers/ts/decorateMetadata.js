// TypeScript `emitDecoratorMetadata`: records design-time type metadata
// through `Reflect.metadata` when a reflect-metadata polyfill is loaded,
// and is a no-op decorator otherwise.
function _decorateMetadata(key, value) {
  if (typeof Reflect === "object" && typeof Reflect.metadata === "function") {
    return Reflect.metadata(key, value);
  }
  return function () {};
}
module.exports = _decorateMetadata, module.exports.__esModule = true, module.exports["default"] = module.exports;
