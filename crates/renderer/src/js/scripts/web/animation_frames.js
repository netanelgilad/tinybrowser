// https://html.spec.whatwg.org/multipage/imagebitmap-and-animations.html#animation-frames — the map of animation frame callbacks is native (js/animation_frames.rs) and the rendering step runs it.
{
  // https://html.spec.whatwg.org/multipage/imagebitmap-and-animations.html#dom-animationframeprovider-requestanimationframe
  Object.defineProperty(globalThis, 'requestAnimationFrame', {
    value: function requestAnimationFrame(callback) {
      if (typeof callback !== 'function') {
        throw new TypeError('requestAnimationFrame requires a callback');
      }
      return host.__tbRequestAnimationFrame(callback);
    },
    writable: true, enumerable: true, configurable: true,
  });
  // https://html.spec.whatwg.org/multipage/imagebitmap-and-animations.html#dom-animationframeprovider-cancelanimationframe
  Object.defineProperty(globalThis, 'cancelAnimationFrame', {
    value: function cancelAnimationFrame(handle) {
      host.__tbCancelAnimationFrame(Number(handle));
    },
    writable: true, enumerable: true, configurable: true,
  });
}
