(() => {
  'use strict';

  const data = window.KRYLITE_BENCHMARK;
  const suite = document.getElementById('suite');
  const workload = document.getElementById('workload');
  const metric = document.getElementById('metric');
  const chart = document.getElementById('chart');
  const text = window.kryliteText;
  const steadyHasKrylite = data?.steady?.some(row => row.backend.startsWith('krylite'));
  const names = {
    'krylite': text('Krylite 原生', 'Krylite native'),
    'krylite-file': text('Krylite 0.1.2 文件后端', 'Krylite 0.1.2 file backend'),
    'sqlite': text('直连 SQLite', 'Direct SQLite'),
    'turso': text('Turso 页式 WAL', 'Turso page WAL'),
    'turso-wal': text('Turso 页式 WAL', 'Turso page WAL'),
    'turso-mvcc': 'Turso MVCC',
  };
  const metrics = {
    transactions_per_second: [text('事务吞吐', 'Throughput'), text('每秒事务数', 'Transactions per second'), true, 2],
    request_p99_ms: [text('请求 P99', 'Request P99'), text('请求 P99（ms）', 'Request P99 (ms)'), false, 3],
    checkpoint_p99_ms: [text('检查点 P99', 'Checkpoint P99'), text('检查点 P99（ms）', 'Checkpoint P99 (ms)'), false, 3],
    peak_process_commit_mib: [text('峰值提交内存', 'Peak committed memory'), text('峰值提交内存（MiB）', 'Peak committed memory (MiB)'), false, 3],
    rows_per_second: [text('写入吞吐', 'Write throughput'), text('每秒写入行数', 'Rows written per second'), true, 0],
    queries_per_second: [text('查询吞吐', 'Query throughput'), text('每秒查询数', 'Queries per second'), true, 0],
    write_p99_us: [text('写 P99', 'Write P99'), text('写请求 P99（µs）', 'Write request P99 (µs)'), false, 2],
    read_p99_us: [text('读 P99', 'Read P99'), text('读请求 P99（µs）', 'Read request P99 (µs)'), false, 2],
  };

  const format = (value, digits = 0) => new Intl.NumberFormat('en-US', {
    minimumFractionDigits: digits, maximumFractionDigits: digits,
  }).format(value);
  const axisFormat = new Intl.NumberFormat('en-US', { notation: 'compact', maximumSignificantDigits: 3 });

  function environment(key, version) {
    const room = data.environments[key];
    return [room.cpu, `Windows ${room.windows}`, room.runner_image, room.rust, `SQLite ${room.sqlite}`, `Turso ${version}`]
      .filter(part => part && part !== '/').join(' · ');
  }

  function selectedRows() {
    return suite.value === 'steady' ? data.steady : data.native.filter(row =>
      row.turso_version === suite.value && row.workload === workload.value);
  }

  function availableMetrics() {
    const rows = selectedRows();
    return Object.keys(metrics).filter(key => rows.some(row => Number.isFinite(row[key])));
  }

  function drawChart() {
    const animate = window.kryliteMotion?.canAnimate();
    const previous = animate ? new Map([...chart.querySelectorAll('[data-backend]')].map((entry) => [
      entry.dataset.backend, { fraction: Number(entry.dataset.fraction), top: entry.getBoundingClientRect().top },
    ])) : null;
    const steady = suite.value === 'steady';
    const [label, unit, higher, digits] = metrics[metric.value];
    const rows = selectedRows().filter(row => Number.isFinite(row[metric.value]));
    rows.sort((left, right) => (right[metric.value] - left[metric.value]) * (higher ? 1 : -1));
    const max = Math.max(...rows.map(row => row[metric.value]));
    const magnitude = max > 0 ? 10 ** Math.floor(Math.log10(max / 4)) : 1;
    const step = [1, 2, 5, 10].map(factor => factor * magnitude).find(value => value * 4 >= max);
    const ticks = Array.from({ length: 5 }, (_, index) => {
      const tick = document.createElement('span');
      tick.textContent = axisFormat.format(step * index);
      return tick;
    });
    document.getElementById('chart-ticks').replaceChildren(...ticks);
    const items = rows.map(row => {
      const entry = document.createElement('li');
      const name = document.createElement('span');
      const track = document.createElement('div');
      const bar = document.createElement('i');
      const value = document.createElement('strong');
      const amount = row[metric.value];
      const fraction = amount / (4 * step);
      entry.dataset.backend = row.backend;
      entry.dataset.fraction = fraction;
      entry.style.setProperty('--bar', `${100 * fraction}%`);
      name.className = 'chart-series';
      name.textContent = names[row.backend] ?? row.backend;
      value.textContent = format(amount, digits);
      const low = row[`${metric.value}_min`];
      const high = row[`${metric.value}_max`];
      if (Number.isFinite(low) && Number.isFinite(high)) {
        const range = document.createElement('small');
        range.textContent = `${text('范围', 'Range')} ${format(low, digits)}–${format(high, digits)}`;
        name.append(range);
      }
      track.className = 'track';
      track.setAttribute('aria-hidden', 'true');
      track.append(bar);
      entry.append(name, track, value);
      return entry;
    });
    chart.replaceChildren(...items);
    if (animate) window.kryliteMotion.animateChart(items, previous);
    document.getElementById('chart-title').textContent = steady
      ? text('限内存页式 WAL', 'Memory-capped page WAL')
      : text('原生引擎对照', 'Native engine comparison');
    const context = steady
      ? `${format(data.seed_bytes / 1e6, 1)} MB · ${text('192 MiB 进程内存上限 · FULL 同步', '192 MiB process cap · FULL sync')}`
      : workload.selectedOptions[0].textContent;
    setText('chart-context', context);
    setText('chart-environment', environment(suite.value, steady ? data.versions.at(-1) : suite.value));
    const direction = higher ? text('越高越好', 'Higher is better') : text('越低越好', 'Lower is better');
    setText('metric-title', unit);
    setText('chart-direction', direction);
    setText('chart-announcement', `${suite.selectedOptions[0].textContent} · ${context} · ${label} · ${direction}`);
    const notes = [];
    if (steady) {
      if (!steadyHasKrylite) {
        notes.push(text('本次限内存测试只运行了 SQLite 和 Turso。Krylite 的实测结果见「原生对照」。',
          'This memory-capped run measured SQLite and Turso. Choose Native comparison for Krylite results.'));
      } else if (rows.some(row => row.backend === 'krylite-file')) {
        notes.push(text('归档中的 Krylite 0.1.2 文件后端与直连 SQLite 使用同一 SQLite 构建。',
          'The archived Krylite 0.1.2 file backend and direct SQLite used the same SQLite build.'));
      }
      notes.push(text('各后端取三轮中位数。每笔事务更新一行并核对索引 JOIN，页缓存目标为 8 MiB，每 256 笔提交执行截断检查点。',
        'Medians of three trials per backend. Each transaction updates one row and checks an indexed join. The page cache targets 8 MiB, with a truncating checkpoint every 256 commits.'));
    } else {
      notes.push(text('各后端四轮中位数。SQLite 和 Turso 使用页缓存，Krylite 使用内存常驻的原生表。此组未统一进程内存预算。',
        'Medians of four trials per backend. SQLite and Turso use page caches. Krylite uses memory-resident native tables. Process memory budgets vary in this suite.'));
    }
    document.getElementById('chart-note').textContent = notes.join(' ');
  }

  function syncControls() {
    const selected = metric.value;
    const options = availableMetrics();
    metric.replaceChildren(...options.map(key => new Option(metrics[key][0], key)));
    if (options.includes(selected)) metric.value = selected;
    document.getElementById('workload-control').hidden = suite.value === 'steady';
    document.getElementById('steady-details').hidden = suite.value !== 'steady';
    drawChart();
  }

  function fillTable(id, rows) {
    const body = document.getElementById(id);
    if (!body) return;
    body.replaceChildren();
    for (const [label, ...values] of rows) {
      const row = body.insertRow();
      const heading = document.createElement('th');
      heading.scope = 'row';
      heading.textContent = label;
      row.append(heading);
      for (const value of values) row.insertCell().textContent = value;
    }
  }

  function setText(id, value) {
    const element = document.getElementById(id);
    if (element) element.textContent = value;
  }

  function showEvidence() {
    const { source } = data;
    document.querySelectorAll('[data-benchmark-run]').forEach(link => { link.href = source.url; });
    const provenance = document.getElementById('benchmark-source');
    const run = document.createElement('a');
    run.href = source.url;
    run.textContent = `GitHub Actions #${source.run}`;
    const stamp = source.date.replace('T', ' ').replace('+00:00', ' UTC');
    provenance.replaceChildren(run, ` · Krylite ${source.version} · ${text('尝试', 'Attempt')} ${source.attempt} · ${source.commit.slice(0, 12)} · ${stamp}`);
    provenance.hidden = false;

    const total = data.tests.reduce((sum, row) => sum + row.passed, 0);
    const branches = data.coverage.branches;
    const passed = data.recovery.filter(row => row.integrity === 'ok').length;
    setText('test-total', format(total));
    setText('branch-coverage', `${format(100 * branches.covered / branches.count, 2)}%`);
    setText('branch-coverage-count', `${format(branches.covered)} / ${format(branches.count)}`);
    setText('recovery-total', `${passed} / ${data.recovery.length}`);
    setText('verification-summary', text(
      `本次运行跨平台通过 ${format(total)} 项，${passed} 个 WAL 进程中断场景通过重开与完整性检查。`,
      `This run passed ${format(total)} tests across platforms and ${passed} WAL process-interruption recovery cases.`,
    ));
    const sqlValidation = document.getElementById('sql-validation');
    if (sqlValidation) sqlValidation.hidden = false;
    fillTable('sql-validation-rows', data.tests.map(row => {
      const faults = data.faults.find(result => result.runner === row.runner);
      const file = data.sql_file.find(result => result.runner === row.runner && row.mode === 'all-features');
      return [row.runner, row.mode, row.sqlite, row.passed, row.differential,
        file ? `${file.cases} / ${file.queries} / ${file.errors}` : '—',
        row.mode === 'default' ? '—' : faults?.compound ?? '—'];
    }));
    const overview = document.getElementById('compare-overview-card');
    if (overview) overview.hidden = false;
  }

  function showConcurrency() {
    const connections = document.getElementById('connections');
    if (!connections || !data.concurrent?.length) return;
    const counts = [...new Set(data.concurrent.map(row => row.workers))].sort((left, right) => left - right);
    connections.replaceChildren(...counts.map(count => new Option(format(count), count)));
    if (counts.includes(4)) connections.value = '4';
    const render = () => fillTable('concurrent-rows', data.concurrent.filter(row => row.workers === Number(connections.value)).map(row => [
      names[row.backend] ?? row.backend,
      `${format(row.transactions_per_second, 2)} [${format(row.transactions_per_second_min, 2)}–${format(row.transactions_per_second_max, 2)}]`,
      format(row.request_p99_ms, 3), format(row.retries, 1), `${format(row.retry_pct, 2)}%`, format(row.final_checkpoint_ms, 3),
    ]));
    connections.addEventListener('change', render);
    const preview = data.versions.at(-1);
    setText('concurrent-environment', environment(preview, preview));
    render();
    document.getElementById('concurrency-filter').hidden = false;
    document.getElementById('concurrency-results').hidden = false;
    document.getElementById('concurrency-unavailable').hidden = true;
  }

  if (data?.steady?.length && data?.native?.length) {
    showEvidence();
    showConcurrency();
    if (!steadyHasKrylite) {
      suite.options[0].textContent = text('限内存 WAL · SQLite / Turso', 'Capped WAL · SQLite / Turso');
    }
    data.versions.forEach(version => {
      suite.add(new Option(`${text('原生对照', 'Native comparison')} · Turso ${version}`, version));
    });
    suite.value = data.versions.at(-1);
    fillTable('trial-rows', data.trials.map(row => [
      row.trial, names[row.backend], (row.request_p99_us / 1000).toFixed(3), row.checkpoint_count,
    ]));
    fillTable('recovery-rows', data.recovery.map(row => [
      names[row.backend], row.stage === 'committed' ? text('提交后', 'After commit') : text('提交前', 'Before commit'),
      row.reopen_verify_ms.toFixed(3), row.integrity,
    ]));
    for (const id of ['interactive-controls', 'chart-metadata', 'chart-plot']) {
      document.getElementById(id).hidden = false;
    }
    syncControls();
    suite.addEventListener('change', syncControls);
    workload.addEventListener('change', syncControls);
    metric.addEventListener('change', drawChart);
  }

  const copy = document.getElementById('copy-code');
  if (copy && navigator.clipboard?.writeText) {
    const status = document.getElementById('copy-status');
    copy.hidden = false;
    copy.addEventListener('click', async () => {
      try {
        await navigator.clipboard.writeText(document.getElementById('dependency').textContent.trim());
        status.textContent = text('已复制', 'Copied');
      } catch {
        status.textContent = text('浏览器限制了剪贴板访问，可直接选中代码复制。', 'Clipboard access was blocked. Select the code to copy it manually.');
      }
    });
  }

  const canvas = document.getElementById('storage-art');
  const ctx = canvas?.getContext('2d');
  if (!ctx) return;
  const width = 700;
  const height = 540;
  const dpr = Math.min(window.devicePixelRatio || 1, 2);
  canvas.width = Math.ceil((canvas.clientWidth || width) * dpr);
  canvas.height = Math.ceil(canvas.width * height / width);
  ctx.scale(canvas.width / width, canvas.height / height);

  function polygon(points, fill, stroke, thickness = 1) {
    ctx.beginPath();
    points.forEach(([x, y], index) => index ? ctx.lineTo(x, y) : ctx.moveTo(x, y));
    ctx.closePath();
    if (fill) { ctx.fillStyle = fill; ctx.fill(); }
    if (stroke) { ctx.strokeStyle = stroke; ctx.lineWidth = thickness; ctx.stroke(); }
  }

  function line(points, stroke, thickness = 1) {
    ctx.beginPath();
    points.forEach(([x, y], index) => index ? ctx.lineTo(x, y) : ctx.moveTo(x, y));
    ctx.strokeStyle = stroke;
    ctx.lineWidth = thickness;
    ctx.stroke();
  }

  const haze = ctx.createRadialGradient(360, 274, 28, 360, 274, 278);
  haze.addColorStop(0, '#156e74a0');
  haze.addColorStop(.62, '#1638564a');
  haze.addColorStop(1, '#090f1900');
  ctx.fillStyle = haze;
  ctx.fillRect(0, 0, width, height);

  for (let y = 49; y < 500; y += 19) {
    for (let x = 40; x < 670; x += 19) {
      const weight = Math.max(0, 1 - Math.hypot(x - 360, y - 275) / 335);
      ctx.fillStyle = `rgba(113, 190, 222, ${weight * .47})`;
      ctx.fillRect(x, y, weight > .5 ? 1.5 : 1, weight > .5 ? 1.5 : 1);
    }
  }

  const point = (u, v, layer = 0) => [111 + 194 * u + 260 * v, 231 + 110 * u - 110 * v + layer];
  const plane = [point(0, 0), point(0, 1), point(1, 1), point(1, 0)];
  for (const offset of [82, 52, 23, 0]) {
    const top = plane.map(([x, y]) => [x, y + offset]);
    const [left, , right, front] = top;
    const under = ([x, y]) => [x, y + 12];
    polygon([left, front, under(front), under(left)], offset ? '#123a4d' : '#1b5663', '#3a8095');
    polygon([front, right, under(right), under(front)], offset ? '#102637' : '#134252', '#396879');
    const gradient = ctx.createLinearGradient(140, 150 + offset, 505, 320 + offset);
    gradient.addColorStop(0, offset ? '#142c42' : '#154950');
    gradient.addColorStop(1, offset ? '#0c2534' : '#102d43');
    if (offset === 0) { ctx.shadowColor = '#4dd9c88a'; ctx.shadowBlur = 20; }
    polygon(top, gradient, offset ? '#5495ab' : '#8ef2e3', offset ? 1 : 1.6);
    ctx.shadowBlur = 0;
  }

  for (let tick = 1; tick < 12; tick++) {
    const n = tick / 12;
    line([point(n, 0), point(n, 1)], '#7ad2d72c');
    line([point(0, n), point(1, n)], '#7ad2d72c');
  }
  const nodes = [[.21, .24], [.21, .52], [.43, .52], [.43, .72], [.70, .72], [.70, .87]];
  ctx.shadowColor = '#81fce1';
  ctx.shadowBlur = 13;
  line(nodes.map(([u, v]) => point(u, v)), '#8afce6', 2.2);
  ctx.shadowBlur = 5;
  for (const [u, v] of nodes) {
    const d = .024;
    polygon([point(u-d, v-d), point(u-d, v+d), point(u+d, v+d), point(u+d, v-d)], '#a1ffea', '#a1ffea');
  }
  ctx.shadowBlur = 0;
  for (const [u, v] of [[.32, .20], [.58, .29], [.77, .39], [.67, .18], [.82, .52], [.34, .79]]) {
    const d = .042;
    polygon([point(u-d, v-d), point(u-d, v+d), point(u+d, v+d), point(u+d, v-d)], '#4f9fa94b', '#69bcc780');
  }
  line([[528, 189], [603, 138], [638, 138]], '#6a9db9a6');
  line([[249, 367], [201, 427], [121, 427]], '#6a9db9a6');
  for (const [x, y] of [[528, 189], [249, 367]]) {
    ctx.beginPath();
    ctx.arc(x, y, 3, 0, Math.PI * 2);
    ctx.fillStyle = '#87f5e0';
    ctx.fill();
  }
})();
