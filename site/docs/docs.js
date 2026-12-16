const content = document.querySelector('#docs-main');
const topics = [...content.querySelectorAll('[data-topic]')];
const menu = document.querySelector('.docs-menu');
const nav = document.querySelector('#docs-nav');
const search = document.querySelector('#docs-filter');
const groups = [...nav.querySelectorAll('.docs-group')];
const links = [...nav.querySelectorAll('a')];
const outline = document.querySelector('#docs-outline');
const filterStatus = document.querySelector('#docs-filter-status');
const noResults = document.querySelector('#docs-no-results');
const copyStatus = document.querySelector('#docs-copy-status');
const text = window.kryliteText;
const docsTitle = text('Krylite 文档', 'Krylite Docs');
let openGroups = null;
let currentTopic = topics[0];

function hashTarget() {
  return document.getElementById(location.hash.slice(1));
}

function showTopic(target) {
  if (target !== content) currentTopic = target?.closest('[data-topic]') ?? topics[0];
  for (const topic of topics) topic.hidden = topic !== currentTopic;
  for (const link of links) {
    if (link.hash === `#${currentTopic.id}`) link.setAttribute('aria-current', 'location');
    else link.removeAttribute('aria-current');
  }

  const headings = [...currentTopic.querySelectorAll('h2[id]')];
  outline.replaceChildren(...headings.map((heading) => {
    const link = document.createElement('a');
    link.href = `#${heading.id}`;
    link.textContent = heading.textContent;
    return link;
  }));
  outline.parentElement.hidden = headings.length === 0;

  const title = currentTopic.querySelector('h1').textContent;
  document.title = currentTopic === topics[0] ? docsTitle : `${title} · ${docsTitle}`;
  if (!openGroups) nav.querySelector('[aria-current]')?.closest('details')?.setAttribute('open', '');
  if (target && target !== content) {
    if (target === currentTopic) window.scrollTo(0, 0);
    else target.scrollIntoView();
  }
}

function applyFilter() {
  const query = search.value.normalize('NFKC').trim().toLowerCase();
  const terms = query.split(/\s+/u).filter(Boolean);
  if (terms.length && !openGroups) openGroups = groups.map((group) => group.open);
  let matchCount = 0;
  for (const link of links) {
    const keywords = `${link.textContent} ${link.dataset.keywords ?? ''}`.normalize('NFKC').toLowerCase();
    link.hidden = !terms.every((term) => keywords.includes(term));
    if (!link.hidden) matchCount += 1;
  }
  for (const [index, group] of groups.entries()) {
    group.hidden = !group.querySelector('a:not([hidden])');
    if (terms.length) group.open = !group.hidden;
    else if (openGroups) group.open = openGroups[index];
  }
  if (!terms.length) openGroups = null;
  noResults.hidden = matchCount !== 0;
  filterStatus.textContent = terms.length ? text(`找到 ${matchCount} 个文档主题`, `${matchCount} matching topics`) : '';
}

menu.addEventListener('click', () => {
  menu.setAttribute('aria-expanded', String(menu.getAttribute('aria-expanded') !== 'true'));
});
search.addEventListener('input', applyFilter);
search.addEventListener('keydown', (event) => {
  if (event.key === 'Escape' && search.value) {
    event.preventDefault();
    search.value = '';
    applyFilter();
  }
});
document.addEventListener('keydown', (event) => {
  if (event.key !== '/' || event.altKey || event.ctrlKey || event.metaKey ||
      event.target.closest('input, textarea, select, [contenteditable]')) return;
  event.preventDefault();
  menu.setAttribute('aria-expanded', 'true');
  search.focus();
});
nav.addEventListener('click', (event) => {
  const link = event.target.closest('a[href^="#"]');
  if (!link || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
  if (search.value) {
    search.value = '';
    applyFilter();
  }
  menu.setAttribute('aria-expanded', 'false');
  content.focus({ preventScroll: true });
});

if (navigator.clipboard?.writeText) {
  for (const pre of content.querySelectorAll('pre[data-label]')) {
    const shell = document.createElement('div');
    shell.className = 'docs-code';
    const bar = document.createElement('div');
    bar.className = 'code-head';
    const label = document.createElement('span');
    label.textContent = pre.dataset.label;
    const button = document.createElement('button');
    button.type = 'button';
    button.textContent = text('复制', 'Copy');
    button.setAttribute('aria-label', text(`复制 ${label.textContent} 代码`, `Copy ${label.textContent} code`));
    button.addEventListener('click', async () => {
      try {
        await navigator.clipboard.writeText(pre.querySelector('code').textContent);
        button.textContent = text('已复制', 'Copied');
        copyStatus.textContent = text('已复制代码', 'Code copied');
      } catch {
        button.textContent = text('复制失败', 'Copy failed');
        copyStatus.textContent = text('复制失败，可选中代码后手动复制', 'Copy failed. Select the code to copy it manually.');
      }
    });
    bar.append(label, button);
    pre.before(shell);
    shell.append(bar, pre);
  }
}

menu.hidden = false;
search.parentElement.hidden = false;
document.body.classList.add('docs-enhanced');
window.addEventListener('hashchange', () => {
  const target = hashTarget();
  const next = target?.closest('[data-topic]') ?? topics[0];
  if (target === content || next === currentTopic || !window.kryliteMotion) showTopic(target);
  else window.kryliteMotion.transition(() => showTopic(hashTarget()), content);
});
showTopic(hashTarget());
