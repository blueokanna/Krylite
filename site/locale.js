(() => {
  'use strict';

  const english = document.documentElement.lang === 'en';
  window.kryliteText = (chinese, translation) => english ? translation : chinese;

  const alternate = document.querySelector('[data-locale-link]');
  if (!alternate) return;
  const base = new URL(alternate.href);
  function sync() {
    base.hash = location.hash;
    alternate.href = base.href;
  }
  window.addEventListener('hashchange', sync);
  sync();
})();
