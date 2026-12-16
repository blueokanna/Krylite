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
let openGroups = null;
let currentTopic = topics[0];

function showTopic() {
  const target = document.getElementById(location.hash.slice(1));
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
  document.title = currentTopic === topics[0] ? 'Krylite 文档' : `${title} · Krylite 文档`;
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
  filterStatus.textContent = terms.length ? `找到 ${matchCount} 个文档主题` : '';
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
    button.textContent = '复制';
    button.setAttribute('aria-label', `复制 ${label.textContent} 代码`);
    button.addEventListener('click', async () => {
      try {
        await navigator.clipboard.writeText(pre.querySelector('code').textContent);
        button.textContent = '已复制';
        copyStatus.textContent = '已复制代码';
      } catch {
        button.textContent = '复制失败';
        copyStatus.textContent = '复制失败，可选中代码后手动复制';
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
window.addEventListener('hashchange', showTopic);
showTopic();
