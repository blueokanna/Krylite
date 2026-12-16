(() => {
  'use strict';

  const data = window.KRYLITE_BENCHMARK;
  const suite = document.getElementById('suite');
  const workload = document.getElementById('workload');
  const metric = document.getElementById('metric');
  const chart = document.getElementById('chart');
  const names = {
    'krylite': 'Krylite 原生', 'krylite-file': 'Krylite 文件后端', 'sqlite': '直连 SQLite',
    'turso': 'Turso 页式 WAL', 'turso-mvcc': 'Turso MVCC',
  };
  const metrics = {
    transactions_per_second: ['事务吞吐', '每秒事务数', true, 2],
    request_p99_ms: ['请求 P99', '请求 P99（ms）', false, 3],
    checkpoint_p99_ms: ['检查点 P99', '检查点 P99（ms）', false, 3],
    peak_process_commit_mib: ['峰值提交内存', '峰值提交内存（MiB）', false, 3],
    rows_per_second: ['写入吞吐', '每秒写入行数', true, 0],
    queries_per_second: ['查询吞吐', '每秒查询数', true, 0],
    write_p99_us: ['写 P99', '写请求 P99（µs）', false, 2],
    read_p99_us: ['读 P99', '读请求 P99（µs）', false, 2],
  };

  function availableMetrics() {
    if (suite.value === 'steady') return Object.keys(metrics).slice(0, 4);
    if (workload.value === 'reads') return ['queries_per_second', 'read_p99_us'];
    if (workload.value === 'writes') return ['rows_per_second', 'write_p99_us'];
    return ['rows_per_second', 'queries_per_second', 'write_p99_us', 'read_p99_us'];
  }

  function drawChart() {
    const steady = suite.value === 'steady';
    const [label, unit, higher, digits] = metrics[metric.value];
    const rows = (steady ? data.steady : data.native.filter(row =>
      row.turso_version === suite.value && row.workload === workload.value))
      .filter(row => Number.isFinite(row[metric.value]));
    rows.sort((left, right) => (right[metric.value] - left[metric.value]) * (higher ? 1 : -1));
    const max = Math.max(...rows.map(row => row[metric.value]));
    const format = new Intl.NumberFormat('en-US', { minimumFractionDigits: digits, maximumFractionDigits: digits });
    const items = rows.map(row => {
      const entry = document.createElement('li');
      const name = document.createElement('span');
      const track = document.createElement('div');
      const bar = document.createElement('i');
      const value = document.createElement('strong');
      const amount = row[metric.value];
      entry.classList.toggle('lead-bar', row.backend.startsWith('krylite'));
      entry.style.setProperty('--bar', `${max > 0 ? 100 * amount / max : 0}%`);
      name.textContent = names[row.backend];
      value.textContent = format.format(amount);
      const low = row[`${metric.value}_min`];
      const high = row[`${metric.value}_max`];
      if (Number.isFinite(low) && Number.isFinite(high)) {
        entry.title = `${label} · 各轮范围 ${format.format(low)}–${format.format(high)}`;
      }
      track.className = 'track';
      track.setAttribute('aria-hidden', 'true');
      track.append(bar);
      entry.append(name, track, value);
      return entry;
    });
    chart.replaceChildren(...items);
    document.getElementById('chart-title').textContent = steady ? '限内存页式 WAL' : `原生引擎对照 · Turso ${suite.value}`;
    document.getElementById('chart-context').textContent = steady
      ? '270 MB 数据库 · 192 MiB 进程内存上限 · FULL 同步'
      : `${workload.selectedOptions[0].textContent} · 4 轮计量 · 原生内存工作集`;
    document.getElementById('metric-title').textContent = `${unit} · 越${higher ? '高' : '低'}越好`;
    document.getElementById('chart-note').textContent = steady
      ? '各后端三轮中位数。每 256 笔事务截断检查点。Krylite 文件后端与直连 SQLite 使用同一 SQLite 构建。'
      : '各后端四轮中位数。SQLite 和 Turso 使用页缓存，Krylite 使用内存常驻的原生表。此组未统一进程内存预算。';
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
    for (const values of rows) {
      const row = body.insertRow();
      for (const value of values) row.insertCell().textContent = value;
    }
  }

  if (data?.steady?.length && data?.native?.length) {
    fillTable('trial-rows', data.trials.map(row => [
      row.trial, names[row.backend], (row.request_p99_us / 1000).toFixed(3), row.checkpoint_count,
    ]));
    fillTable('recovery-rows', data.recovery.map(row => [
      names[row.backend], row.stage === 'committed' ? '提交后' : '提交前',
      row.reopen_verify_ms.toFixed(3), row.integrity,
    ]));
    syncControls();
    document.getElementById('interactive-controls').hidden = false;
    suite.addEventListener('change', syncControls);
    workload.addEventListener('change', syncControls);
    metric.addEventListener('change', drawChart);
  }

  if (navigator.clipboard?.writeText) {
    const copy = document.getElementById('copy-code');
    const status = document.getElementById('copy-status');
    copy.hidden = false;
    copy.addEventListener('click', async () => {
      try {
        await navigator.clipboard.writeText(document.getElementById('dependency').textContent.trim());
        status.textContent = '已复制';
      } catch {
        status.textContent = '浏览器限制了剪贴板访问，可直接选中代码复制。';
      }
    });
  }

  const canvas = document.getElementById('storage-art');
  const ctx = canvas.getContext('2d');
  if (!ctx) return;
  const width = 700;
  const height = 540;
  const scale = Math.min(window.devicePixelRatio || 1, 2);
  canvas.width = width * scale;
  canvas.height = height * scale;
  ctx.scale(scale, scale);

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
