(() => {
  'use strict';

  const reduced = matchMedia('(prefers-reduced-motion: reduce)');
  const timing = { duration: 420, easing: 'cubic-bezier(.2,.75,.25,1)' };
  const root = document.documentElement;
  let activeTransition;
  let activeContentAnimation;

  function canAnimate() {
    return !reduced.matches && !document.hidden;
  }

  function transition(update, content) {
    activeTransition?.skipTransition();
    activeContentAnimation?.cancel();
    if (!canAnimate()) {
      update();
      return;
    }
    if (!document.startViewTransition || matchMedia('(max-width: 740px)').matches) {
      update();
      activeContentAnimation = content.animate?.([
        { opacity: .55, transform: 'translateY(4px)' }, { opacity: 1, transform: 'none' },
      ], timing);
      return;
    }
    root.dataset.topicTransition = '';
    const current = document.startViewTransition(update);
    activeTransition = current;
    const finish = () => {
      if (activeTransition !== current) return;
      delete root.dataset.topicTransition;
      activeTransition = undefined;
    };
    current.ready.catch(() => {});
    current.finished.then(finish, finish);
  }

  function animateChart(entries, previous) {
    if (!canAnimate() || !Element.prototype.animate) return;
    const positions = entries.map((entry) => entry.getBoundingClientRect().top);
    for (const [index, entry] of entries.entries()) {
      const prior = previous.get(entry.dataset.backend);
      const offset = prior ? prior.top - positions[index] : 0;
      if (offset) entry.animate([{ transform: `translateY(${offset}px)` }, { transform: 'none' }], timing);
      const bar = entry.querySelector('.track i');
      const fraction = Number(entry.dataset.fraction);
      if (fraction <= 0) continue;
      const initial = prior ? prior.fraction / fraction : .18;
      if (initial !== 1) {
        bar.animate([{ transform: `scaleX(${initial})` }, { transform: 'scaleX(1)' }], timing);
      }
    }
  }

  const glows = [...document.querySelectorAll('[data-ambient]')];
  if (glows.length && 'IntersectionObserver' in window && Element.prototype.animate) {
    const visible = new Map(glows.map((glow) => [glow, false]));
    const animations = new Map();
    const observer = new IntersectionObserver((entries) => {
      for (const entry of entries) visible.set(entry.target, entry.isIntersecting);
      reconcile();
    });

    function reconcile() {
      if (!canAnimate()) {
        activeTransition?.skipTransition();
        activeContentAnimation?.cancel();
      }
      for (const [glow, onscreen] of visible) {
        let animation = animations.get(glow);
        if (reduced.matches) {
          animation?.cancel();
          animations.delete(glow);
        } else if (onscreen && !document.hidden) {
          if (!animation) {
            animation = glow.animate([
              { transform: 'translate3d(-4%, 2%, 0) scale(.92)', opacity: .58 },
              { transform: 'translate3d(6%, -5%, 0) scale(1.08)', opacity: .87 },
            ], { duration: 6800, easing: 'ease-in-out', iterations: Infinity, direction: 'alternate' });
            animations.set(glow, animation);
          }
          animation.play();
        } else {
          animation?.pause();
        }
      }
    }

    for (const glow of glows) observer.observe(glow);
    document.addEventListener('visibilitychange', reconcile);
    reduced.addEventListener('change', reconcile);
  }

  window.kryliteMotion = Object.freeze({ transition, animateChart, canAnimate });
})();
