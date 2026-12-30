const secret = location.hash.slice(1);
if (location.hash) history.replaceState(null, '', location.pathname);

const $ = selector => document.querySelector(selector);
const dialog = $('#dialog');
const escape = value => String(value ?? '').replace(/[&<>"']/g, char =>
  ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[char]);
const iconSvg = name => name ? `<svg aria-hidden="true"><use href="#i-${name}"/></svg>` : '';
const button = (action, text, glyph = '', classes = 'btn', title = '', disabled = false) =>
  `<button type="button" class="${classes}" data-a="${escape(action)}"${title ? ` aria-label="${escape(title)}" title="${escape(title)}"` : ''}${classes === 'nav on' || classes === 'active' ? ' aria-current="page"' : ''}${disabled ? ' disabled' : ''}>${iconSvg(glyph)}${text}</button>`;
const icon = (action, glyph, title) => button(action, '', glyph, 'icon ghost', title);
const textButton = (action, text, glyph) => button(action, text, glyph, 'text');
const badge = (text, ready = false) => `<span class="badge${ready ? ' ok' : ''}">${escape(text)}</span>`;
const pill = text => `<span class="pill">${iconSvg('git-branch')}${escape(text)}</span>`;
const count = number => `<span class="count">${number}</span>`;
const note = html => `<div class="info">${html}</div>`;
const box = (title, body, controls = '') => `<section class="box"><div class="boxhead spread"><h2>${title}</h2>${controls}</div>${body}</section>`;
const empty = (glyph, title, body, controls = '') =>
  `<div class="empty">${iconSvg(glyph)}<h2>${title}</h2><p>${body}</p>${controls}</div>`;
const summary = (title, body) => `<div class="grow"><b class="itemname">${title}</b><small>${body}</small></div>`;
const kv = (title, body, controls = '') => `<div class="kv">${summary(title, `<p>${body}</p>`)}<div class="row pageTools">${controls}</div></div>`;
const heading = (title, body, controls = '') =>
  `<div class="title spread heading"><div><h1>${title}</h1><p class="path">${body}</p></div><div class="row actions">${controls}</div></div>`;
const input = (label, name, value = '', options = {}) =>
  `<label>${label}<input autocomplete="off" name="${name}" value="${escape(value)}"${options.placeholder ? ` placeholder="${escape(options.placeholder)}"` : ''}${options.optional ? '' : ' required'}></label>`;
const select = (label, name, options, value) =>
  `<label>${label}<select name="${name}" required>${options.map(([key, title]) =>
    `<option value="${escape(key)}"${key === value ? ' selected' : ''}>${escape(title)}</option>`).join('')}</select></label>`;
const command = value => `<div class="row"><pre class="grow">${escape(value)}</pre>${icon('copy:' + value, 'copy', 'Copy')}</div>`;
const check = text => `<label class="row line"><input name="confirm" type="checkbox" required>${text}</label>`;
const shellQuote = value => "'" + String(value).replaceAll("'", "'\\''") + "'";
const localCommand = (path, args) => `git -C ${shellQuote(path)} ${args}`;
const avatar = name => `<span class="avatar" aria-hidden="true">${escape(name.trim().split(/[\s_-]+/).slice(0, 2).map(word => word[0]).join('').toUpperCase() || 'GP')}</span>`;
const modeName = mode => ({ read: 'Read', push: 'Push', write: 'Write', inbox: 'Inbox', direct: 'Write', auto: 'Automatic' })[mode] || 'Automatic';

let token;
let snapshot;
let page = 'repos';
let active;
let detail;
let detailsError;
let diff;
let diffError;
let diffTruncated = false;
let fileIndex = 0;
let stagedDiff = false;
let draft = '';
let filter = '';
let peerChoice = '';
let discovering = false;
let discovery = new Map();
let activity;
let activityError;
let activityKind = 'all';
let activityRepo = 'all';
let activityPeer = 'all';
let toastTimer;
let dialogAction;
let dialogRevision;
let dialogSequence = 0;
let repoSequence = 0;
let syncing = false;
let busy = false;
let local = new Map();
const session = [];
const lastDirectPush = new Map();
const tabs = [
  ['overview', 'Overview', 'squares-four'],
  ['changes', 'Changes', 'git-diff'],
  ['history', 'History', 'clock-counter-clockwise'],
  ['branches', 'Branches', 'git-branch'],
  ['access', 'Access', 'users'],
];

async function request(path, data, bearer) {
  const headers = { 'Content-Type': 'application/json' };
  if (bearer) headers.Authorization = 'Bearer ' + bearer;
  const response = await fetch(path, { method: 'POST', headers, body: JSON.stringify(data), cache: 'no-store', credentials: 'omit', redirect: 'error' });
  const result = await response.json().catch(() => null);
  if (!response.ok) throw new Error(result?.error || `Request failed (${response.status})`);
  if (result === null) throw new Error('Invalid response from git peer');
  return result;
}

function api(op, fields = {}, revision) {
  return request('/api', { op, revision, ...fields }, token);
}

function toast(message) {
  const element = $('#toast');
  element.textContent = message;
  element.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { element.hidden = true; }, 4000);
}

function show(title, body, submitLabel, submit, kind = 'primary') {
  dialogSequence++;
  dialogAction = submit;
  dialogRevision = snapshot.revision;
  dialog.innerHTML = `<div class="spread"><h2 id="dialog-title">${escape(title)}</h2>${icon('close', 'x', 'Close dialog')}</div>
    <form class="stack">${body}<p class="red" id="err" role="alert"></p>${submitLabel ?
      `<div class="foot row">${button('close', 'Cancel')}<button type="submit" class="btn ${kind}">${escape(submitLabel)}</button></div>` : ''}</form>`;
  if (!dialog.open) dialog.showModal();
  dialog.scrollTop = 0;
  dialog.querySelector('input:not([type=checkbox]), select, textarea')?.focus();
}

function fail(error) {
  if (dialog.open) $('#err').textContent = error.message;
  else toast(error.message);
}

async function mutate(op, fields, message, revision = snapshot.revision) {
  if (busy) throw new Error('Wait for the current operation to finish.');
  busy = true;
  const sequence = dialogSequence;
  try {
    let result;
    try {
      result = await api(op, fields, revision);
    } catch (error) {
      // A Git request may change local state even if it fails.
      await refresh().catch(() => {});
      throw error;
    }
    if (dialog.open && dialogSequence === sequence) dialog.close();
    session.unshift({ op, message });
    session.length = Math.min(session.length, 20);
    try {
      await refresh();
      toast(message);
    } catch (error) {
      toast(`${message}. Refresh failed. ${error.message}`);
    }
    return result;
  } finally {
    busy = false;
  }
}

function repoKey(repository) {
  return repository?.selector;
}

function repositories() {
  const registered = snapshot.repositories.map(repo => ({ ...repo, selector: repo.name, registered: true }));
  return [...registered, ...[...local.values()].filter(repo => !registered.some(item => item.path === repo.path))];
}

function selectRepo() {
  return repositories().find(repo => repoKey(repo) === active);
}

function grants(repo) {
  return snapshot.grants.filter(grant => grant.repo === repo.name);
}

function peerName(key) {
  return snapshot.peers.find(peer => peer.key === key)?.label || `${key.slice(0, 12)}…`;
}

function identityLabel() { return snapshot.identity?.label || 'This device'; }

function serviceLabel() {
  const service = snapshot.service;
  if (service.ready) return 'Serving';
  if (service.state === 'starting') return 'Starting';
  if (service.state === 'failed') return 'Service failed';
  if (service.state === 'configuration_error') return 'Configuration error';
  if (service.state === 'not_ready') return 'Waiting for listener';
  if (service.state === 'unknown') return 'Status unavailable';
  return 'Stopped';
}

function repositoryState(repo) {
  if (!repo.registered) return 'Local only';
  if (repo.state === 'unpinned') return 'Confirm path';
  if (repo.state !== 'available') return 'Unavailable';
  const readers = grants(repo).length;
  return readers ? `${readers} ${readers === 1 ? 'reader' : 'readers'}` : 'Private';
}

function rememberPath(path, bare = false, selector = path) {
  if (!path) return;
  local.set(path, { selector, gitAvailable: selector !== path, name: path.split('/').filter(Boolean).at(-1) || path, path, bare, registered: false });
}

async function refresh() {
  const before = snapshot;
  snapshot = await api('snapshot');
  if (snapshot.checkout_root) rememberPath(snapshot.checkout_root, false, snapshot.checkout_selector || snapshot.checkout_root);
  if (active && !selectRepo()) {
    const previous = before?.repositories.find(repo => repo.name === active);
    if (previous) active = repositories().find(repo => repo.path === previous.path)?.selector;
    if (!active || !selectRepo()) page = 'repos';
  }
  if (tabs.some(([key]) => key === page)) await loadDetail();
  if (page === 'incoming' || (detail?.bare && page === 'overview')) await loadActivity();
  render();
}

async function loadDetail() {
  const repository = selectRepo();
  if (!repository?.registered && !repository?.gitAvailable) {
    detail = null;
    detailsError = null;
    return;
  }
  const selector = active;
  const sequence = ++repoSequence;
  try {
    const result = await api('git-detail', { repo: selector });
    if (sequence !== repoSequence || selector !== active) return;
    detail = result;
    detailsError = null;
    fileIndex = Math.min(fileIndex, Math.max(0, detail.files.length - 1));
    if (page === 'changes') await loadDiff(sequence);
  } catch (error) {
    if (sequence !== repoSequence || selector !== active) return;
    detail = null;
    detailsError = error.message;
  }
}

async function loadDiff(sequence = ++repoSequence) {
  diff = '';
  diffError = null;
  diffTruncated = false;
  const file = detail?.files[fileIndex];
  if (!file) return;
  const hasWorktreeChange = file.worktree && ![' ', '.', '?'].includes(file.worktree);
  if (!file.staged) stagedDiff = false;
  else if (!hasWorktreeChange) stagedDiff = true;
  try {
    const result = await api('git-diff', { repo: active, path: file.path, staged: stagedDiff });
    if (sequence === repoSequence) {
      diff = result.diff;
      diffTruncated = result.truncated;
    }
  } catch (error) {
    if (sequence === repoSequence) diffError = error.message;
  }
}

async function loadActivity() {
  try {
    activity = await api('activity');
    activityError = null;
  } catch (error) {
    activityError = error.message;
  }
}

async function go(next) {
  if (dialog.open) dialog.close();
  page = next;
  render();
  window.scrollTo(0, 0);
  if (next === 'incoming' || (next === 'overview' && detail?.bare)) await loadActivity();
  if (next === 'changes') await loadDiff();
  render();
}

async function openRepo(selector) {
  active = selector;
  detail = null;
  detailsError = null;
  fileIndex = 0;
  stagedDiff = false;
  draft = '';
  page = 'overview';
  if (dialog.open) dialog.close();
  render();
  window.scrollTo(0, 0);
  await loadDetail();
  if (detail?.bare) await loadActivity();
  render();
}

const nav = (action, label, glyph, selected, total) =>
  button(action, `<span class="ell">${escape(label)}</span>${total ? `<span class="sub">${count(total)}</span>` : ''}`,
    glyph, 'nav' + (selected ? ' on' : ''), label);

function render() {
  const focused = document.activeElement;
  const restoreAction = $('#app').contains(focused) ? focused.dataset.a : undefined;
  const restoreStage = $('#app').contains(focused) ? focused.dataset.stage : undefined;
  const repo = selectRepo();
  const inRepo = repo && tabs.some(([name]) => name === page);
  const title = ({ repos: 'Repositories', remote: 'Shared with me', peers: 'Peers', incoming: 'Activity',
    settings: 'Settings', session: 'Session log' })[page] || 'Repositories';
  const registered = snapshot.repositories.filter(item => item.state === 'available').length;
  const sidebar = `<aside aria-label="Workspace">
    <div class="brand"><div class="logo">${iconSvg('git-fork')}</div><strong>git peer</strong></div>
    <nav class="workspace" aria-label="Workspace pages">
    ${nav('repos', 'Repositories', 'folders', page === 'repos', repositories().length)}
    ${nav('remote', 'Shared with me', 'globe', page === 'remote')}
    ${nav('peers', 'Peers', 'users', page === 'peers')}
    ${nav('incoming', 'Activity', 'pulse', page === 'incoming')}</nav>
    <nav class="local" aria-label="Local repositories"><div class="section spread">Local repositories${icon('addmenu', 'plus', 'Add repository')}</div>
    ${repositories().map(item => nav('repo:' + item.selector, item.name, 'git-branch', inRepo && active === item.selector,
      active === item.selector ? detail?.files.length : 0)).join('')}</nav>
    <div class="sidefoot">
    ${button('service', `<div class="spread"><div class="row"><i class="dot${snapshot.service.ready ? '' : ' off'}"></i>${serviceLabel()}</div>${iconSvg('caret-right')}</div><small>${registered} ready to share</small>`, '', 'service', 'Service status')}
    ${nav('settings', 'Settings', 'gear-six', page === 'settings')}<div class="divider"></div>
    ${button('identity', avatar(identityLabel()) + `<div class="grow"><b>${escape(identityLabel())}</b><small>${snapshot.identity?.label ? 'This device' : 'Public identity'}</small></div>` + iconSvg('fingerprint'), '', 'profile', 'My identity')}</div>
    </aside>`;
  const breadcrumb = inRepo ? button('repos', 'Repositories', '', 'ghost') + iconSvg('caret-right') + `<b class="ell">${escape(repo.name)}</b>` : `<b>${title}</b>`;
  const pageBody = inRepo ? repoPage(repo) : (pages[page] || pages.repos)();
  $('#app').innerHTML = sidebar + `<main><header class="spread"><div class="crumb">${button('menu', '', 'list', 'icon ghost mobile', 'Navigation')}${breadcrumb}</div>
    <div class="row">${button('palette', '<span>Commands</span><kbd class="key">⌘ K</kbd>', 'magnifying-glass', 'search', 'Search commands')}${icon('session', 'terminal-window', 'Session log')}</div></header>
    <div class="content">${snapshot.config_error ? `<div class="status-banner">${note(escape(snapshot.config_error))}</div>` : ''}${pageBody}</div></main>`;
  if (page === 'repos') filterRepos();
  if (!dialog.open && restoreAction) {
    [...document.querySelectorAll('#app [data-a]')].find(item => item.dataset.a === restoreAction && item.getClientRects().length)?.focus({ preventScroll: true });
  }
  if (!dialog.open && restoreStage !== undefined) {
    [...document.querySelectorAll('#app [data-stage]')].find(item => item.dataset.stage === restoreStage)?.focus({ preventScroll: true });
  }
}

function repoPage(repo) {
  const registered = repo.registered;
  const missingIdentity = registered && repo.state === 'available' && !repo.url;
  const shareAction = missingIdentity ? 'identity' : !registered ? 'registerHere' : repo.state === 'unpinned' ? 'pin' : 'share';
  const shareLabel = missingIdentity ? 'Create identity' : !registered ? 'Register' : repo.state === 'unpinned' ? 'Confirm path' : 'Share';
  if (!registered && !repo.gitAvailable) return heading(escape(repo.name), escape(repo.path),
    button('terminalGit', 'Open in terminal', 'terminal-window') + button('connect', 'Connect', 'plugs-connected') +
    button('registerHere', 'Register', 'share-network', 'btn primary')) +
    box('Local checkout', empty('folder', 'Ready to open in Git', 'Register this checkout to manage it here, or open it in your terminal.'));
  if (detail?.bare || repo.bare) return barePage(repo, shareAction, shareLabel);
  const branch = detail?.branch || (detail?.head ? 'Detached HEAD' : '');
  const actions = detail ? button('fetch', 'Fetch', 'arrow-down') + button('pull', 'Pull', 'arrows-down-up') + button('push', 'Push', 'arrow-up') : '';
  return `<div class="title spread"><div><div class="row"><h1 class="ell">${escape(repo.name)}</h1>
    ${branch ? button('branch', escape(branch) + iconSvg('caret-down'), 'git-branch', 'btn branch', 'Switch branch') : ''}</div>
    <div class="path row">${escape(repo.path)}${icon('copy:' + repo.path, 'copy', 'Copy path')}</div></div><div class="row actions">${actions}
    ${button(shareAction, shareLabel, 'share-network', 'btn primary')}${icon('more', 'dots-three', 'More actions')}</div></div>
    <nav class="tabs" aria-label="Repository sections">${tabs.map(([action, label, glyph]) =>
      button(action, label + (action === 'changes' && detail?.files.length ? ' ' + count(detail.files.length) : ''),
        glyph, page === action ? 'active' : '', label)).join('')}</nav>
    ${page === 'access' ? access(repo) : !detail ? note(escape(detailsError || 'Loading repository…')) :
      ({ overview: () => overview(repo), changes, history: () => commits(false), branches })[page]()}`;
}

function metric(action, glyph, title, value, meta) {
  return button(action, `<span class="row caption">${iconSvg(glyph)}${title}</span><span class="value">${escape(value)}</span><span class="sub">${escape(meta)}</span>`, '', 'metric', title);
}

function histogram(history) {
  const day = Math.floor(Date.now() / 86400000);
  const bins = Array.from({ length: 30 }, () => 0);
  for (const commit of history) {
    const age = day - Math.floor(commit.time / 86400);
    if (age >= 0 && age < bins.length) bins[bins.length - 1 - age]++;
  }
  const max = Math.max(...bins, 1);
  const bars = bins.map((value, index) => {
    const height = value ? Math.max(4, Math.round(44 * value / max)) : 3;
    return `<rect class="${value ? '' : 'zero'}" x="${index * 5}" y="${48 - height}" width="3" height="${height}" rx="1"/>`;
  }).join('');
  return { graph: `<span class="bars"><svg viewBox="0 0 150 48" aria-hidden="true">${bars}</svg></span>`, seen: bins.reduce((total, bin) => total + bin, 0) };
}

function overview(repo) {
  const changed = detail.files.length;
  const staged = detail.files.filter(file => file.staged).length;
  const { upstream, ahead, behind } = detail.sync || {};
  const sync = !upstream ? (detail.remotes.length ? 'No upstream' : 'Local only') : ahead && behind ?
    `${ahead} ahead, ${behind} behind` : ahead ? `${ahead} ahead` : behind ? `${behind} behind` : 'Up to date';
  const { graph, seen } = histogram(detail.history);
  return `<div class="metrics box">
    ${metric('changes', 'git-diff', 'Working tree', changed ? `${changed} changed ${changed === 1 ? 'file' : 'files'}` : 'Clean',
      changed ? `${staged} staged` : 'No changes to commit')}
    ${metric('fetch', 'arrows-down-up', 'Sync status', sync, upstream || 'Choose a remote')}
    ${button('history', `<div class="stack"><span class="caption row">${iconSvg('pulse')}Recent history</span><span class="value">${seen} commits</span><span class="sub">Last 30 days</span></div>${graph}`, '', 'metric row', 'Recent history')}
    </div><div class="columns">${commits(true)}<div class="stack">${remotes()}${readers(repo, true)}</div></div>${lastSubmission(repo)}`;
}

function showTime(seconds) {
  if (!seconds) return '';
  const date = new Date(seconds * 1000);
  return Number.isNaN(date.valueOf()) ? '' : date.toLocaleString([], { dateStyle: 'medium', timeStyle: 'short' });
}

function commitGraph(history, limit) {
  let lanes = [];
  return history.slice(0, limit).map((commit, index) => {
    if (!lanes.includes(commit.oid)) lanes.push(commit.oid);
    const before = [...lanes];
    const column = before.indexOf(commit.oid);
    lanes.splice(column, 1);
    const newParents = commit.parents.filter(parent => !lanes.includes(parent));
    lanes.splice(column, 0, ...newParents);
    const x = lane => 15 + Math.min(lane, 3) * 9;
    const curve = (from, to, start, end) => `M${x(from)} ${start} C${x(from)} ${(start + end) / 2} ${x(to)} ${(start + end) / 2} ${x(to)} ${end}`;
    const edge = (from, to, start, end) =>
      `<path class="lane${from || to ? ' side' : ''}" d="${curve(from, to, start, end)}"/>`;
    const connectors = before.map((oid, lane) => oid === commit.oid ? (index ? edge(lane, lane, 0, 33) : '') :
      edge(lane, lanes.indexOf(oid), 0, 66)).join('') +
      commit.parents.map(parent => edge(column, lanes.indexOf(parent), 33, 66)).join('');
    return `<svg class="graph" viewBox="0 0 52 66" preserveAspectRatio="none" aria-hidden="true">${connectors}
      ${index ? '' : `<circle class="halo" cx="${x(column)}" cy="33" r="8"/>`}<circle class="node${index ? '' : ' head'}" cx="${x(column)}" cy="33" r="4.3"/></svg>`;
  });
}

function commits(short) {
  const history = detail.history;
  const graphs = commitGraph(history, short ? 6 : history.length);
  const rows = graphs.map((graph, index) => {
    const entry = history[index];
    const branch = index === 0 && detail.branch ? pill(detail.branch) : '';
    return button('commitDetail:' + index, graph + `<div class="grow"><div class="row"><span class="ell itemname">${escape(entry.subject || 'Untitled commit')}</span>${branch}</div>
      <div class="sub">${avatar(entry.author)}<span class="ell">${escape(entry.author)}</span><span>·</span><span class="ell">${escape(showTime(entry.time))}</span>${branch}</div></div>
      <span class="hash">${escape(entry.oid.slice(0, 8))}</span>`, '', 'commit', entry.subject || 'Untitled commit');
  });
  return box(short ? 'Recent commits' : 'Commit history', rows.join('') || empty('git-commit', 'No commits yet', 'This repository has no commits on the current branch.'),
    short && history.length ? textButton('history', 'View all', 'arrow-right') : '');
}

function remotes() {
  return box('Remotes', detail.remotes.map((remote, index) => button('remoteInfo:' + index, iconSvg('plugs-connected') +
    summary(escape(remote.name), escape(remote.peer ? `${remote.peer} / ${remote.repository}` : remote.url)) + iconSvg('caret-right'), '', 'lineitem', remote.name)).join('') +
    button('connect', 'Add remote', 'plus', 'listbtn'), count(detail.remotes.length));
}

function readers(repo, compact) {
  if (!repo.registered || repo.state !== 'available') return box('Shared with', empty('lock',
    repo.registered ? 'Repository unavailable' : 'Local only', repo.registered ? 'Verify the registered checkout before sharing.' : 'Register this checkout to share it.',
    !repo.registered ? button('registerHere', 'Register repository') : repo.state === 'unpinned' ? button('pin', 'Confirm path') : ''));
  const list = grants(repo);
  return box('Shared with', list.map(grant => {
    const label = peerName(grant.key);
    return `<div class="lineitem row">${avatar(label)}${button('person:' + grant.key, escape(label), '', 'grow ell')}
      ${compact ? badge(modeName(grant.mode), grant.mode === 'push') : button('permission:' + grant.key, modeName(grant.mode) + iconSvg('caret-down')) + textButton('revoke:' + grant.key, 'Revoke') }</div>`;
  }).join('') + (list.length ? '' : '<div class="inside muted">Nobody has access.</div>') +
    button('grant', 'Grant access', 'user-plus', 'listbtn'), count(list.length));
}

function access(repo) {
  return `<div class="columns"><div class="stack">${readers(repo, false)}${!snapshot.service.ready && repo.registered ?
    note('Sharing is stopped. ' + textButton('start', 'Start sharing')) : ''}</div>${repo.registered ? box('Repository link',
      `<div class="inside stack"><p class="muted">Share this link with admitted readers.</p>${repo.url ? button('share', 'Share repository', 'share-network') : ''}
      ${button('remove', 'Stop sharing', 'folder-minus', 'btn red')}</div>`) : ''}</div>`;
}

function formatDiff(value) {
  if (!value) return '<div class="inside muted">No diff available for this selection.</div>';
  let left = 0;
  let right = 0;
  let inHunk = false;
  const lines = value.replace(/\n$/, '').split('\n').map(line => {
    const hunk = line.match(/^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/);
    if (hunk) {
      left = Number(hunk[1]);
      right = Number(hunk[2]);
      inHunk = true;
      return `<span class="hunk"><i>${escape(line)}</i></span>`;
    }
    if (!inHunk || line.startsWith('diff --git ') || !/^[ +\-]/.test(line)) {
      if (line.startsWith('diff --git ')) inHunk = false;
      return `<span><i>${escape(line)}</i></span>`;
    }
    const plus = line.startsWith('+');
    const minus = line.startsWith('-');
    return `<span class="${plus ? 'plus' : minus ? 'minus' : ''}"><b>${plus ? '' : left++}</b><b>${minus ? '' : right++}</b><i>${escape(line)}</i></span>`;
  });
  return `<pre class="diff" aria-label="Git diff">${lines.join('')}</pre>`;
}

function changes() {
  const files = detail.files;
  const file = files[fileIndex];
  if (!file) return box('Changes', empty('check-circle', 'Working tree clean', 'There are no staged or unstaged changes.', button('history', 'View history', 'clock-counter-clockwise')));
  const staged = files.filter(item => item.staged).length;
  const hasBoth = file.staged && file.worktree && ![' ', '.', '?'].includes(file.worktree);
  const showStaged = file.staged && (stagedDiff || !hasBoth);
  const items = files.map((item, index) => `<div class="file ${index === fileIndex ? 'selected' : ''}">
    <input type="checkbox" aria-label="Stage ${escape(item.path)}" data-stage="${index}"${item.staged ? ' checked' : ''}>
    ${button('file:' + index, `<span class="ell">${escape(item.path)}</span><b class="right muted">${escape((item.index + item.worktree).trim())}</b>`, '', 'mono', item.path)}</div>`).join('');
  return `<div class="changes"><div class="stack">${box('Files · ' + files.length, items +
    (detail.files_truncated ? note('Additional paths are available in Git.') : ''))}
    <div class="row line">${button('stageAll', 'Stage all', 'plus')}${button('unstageAll', 'Unstage all', 'minus', 'btn', '', !staged)}</div>
    <div class="stack"><label>Commit message<textarea id="draft" placeholder="Describe the change…">${escape(draft)}</textarea></label>
    ${button('commit', `Commit staged (${staged})`, 'git-commit', 'btn primary', '', !staged)}<small>On ${escape(detail.branch || 'detached HEAD')} · Local commit</small></div></div>
    ${box(`<span class="mono">${escape(file.path)}</span>`, `<div class="diffmeta">${showStaged ? 'Staged changes' : 'Working tree'}${hasBoth ? textButton('diffMode', showStaged ? 'View working tree' : 'View staged') : ''}</div>
    ${diffTruncated ? note('The diff was shortened to fit this view.') : ''}${diffError ? note(escape(diffError)) : formatDiff(diff)}`,
      button('stage:' + fileIndex, file.staged ? 'Unstage' : 'Stage', file.staged ? 'minus' : 'plus'))}</div>`;
}

function branches() {
  return box('Local branches', detail.branches.map(branch => `<div class="lineitem row">${iconSvg('git-branch')}${summary(escape(branch.name), escape(branch.subject || branch.oid))}
    ${branch.name === detail.branch ? badge('Current', true) : button('switch:' + branch.name, 'Switch')}</div>`).join('') ||
    '<p class="panel-message">There are no local branches yet.</p>', button('newbranch', 'New branch', 'plus'));
}

function modeFor(remote) {
  return (typeof remote?.mode === 'object' && remote.mode !== null ? Object.keys(remote.mode)[0] : remote?.mode || 'auto').toLowerCase();
}

function lastSubmission(repo) {
  const submission = detail.last_submission;
  const direct = lastDirectPush.get(repo.path);
  if (!submission && !direct) return '';
  return `<div class="space stack">
    ${submission ? box('Last submission', kv(escape(submission.remote + ' · ' + submission.reference),
      escape(submission.tip), button('ownTip', 'Fetch submitted tip', 'arrow-down'))) : ''}
    ${direct ? box('Last direct push', kv(escape(direct.remote + ' · ' + direct.branch), escape(direct.tip), badge('Write'))) : ''}
    </div>`;
}

function receiptMode(receipt) {
  return receipt.mode === 'Direct' || receipt.mode === 'direct' ? 'Write' : 'Submission';
}

function barePage(repo, shareAction, shareLabel) {
  const branchesList = detail?.branches || [];
  const receipts = activity?.receipts.filter(item => item.repository === repo.name && receiptMode(item) === 'Write') || [];
  return heading(escape(repo.name) + ' ' + badge('Bare'), escape(repo.path), button(shareAction, shareLabel, 'share-network', 'btn primary')) +
    `<div class="columns"><div class="stack">${box('Server branches', branchesList.map(branch =>
      kv(pill(branch.name), escape(branch.subject), `<code>${escape(branch.oid.slice(0, 8))}</code>`)).join('') ||
      `<p class="panel-message">${escape(detailsError || 'No branches yet.')}</p>`)}
    ${box('Recent updates', receipts.map(receipt => receiptRow(receipt)).join('') || '<p class="panel-message">No confirmed updates.</p>')}</div>
    <div class="stack">${readers(repo, false)}${repo.registered ? button('remove', 'Stop sharing', 'folder-minus') : ''}</div></div>`;
}

function repositoryList() {
  const list = repositories();
  return heading('Repositories', 'Local checkouts and registered repositories.',
    icon('refresh', 'arrows-clockwise', 'Refresh local state') + button('clone', 'Clone', 'copy') + button('addmenu', 'Add repository', 'plus', 'btn primary')) +
    `<div class="stack"><input type="search" id="repo-filter" value="${escape(filter)}" placeholder="Filter repositories…" aria-label="Filter repositories">
    <div class="box">${list.map(repo => button('repo:' + repo.selector, iconSvg('folder') + summary(escape(repo.name), escape(repo.path)) +
      (repo.bare ? '<span class="hideSmall">Bare</span>' : '') + badge(repositoryState(repo)) + iconSvg('caret-right'), '', 'lineitem', repo.name)).join('')}
    ${list.length ? `<div id="no-repo-match" hidden>${empty('magnifying-glass', 'No matching repositories', 'Clear the filter to see all repositories.')}</div>` :
      empty('folders', 'Nothing shared yet', 'Register a local checkout to share it with peers.', button('register', 'Register repository', 'folder-plus'))}</div></div>`;
}

function filterRepos() {
  const rows = [...document.querySelectorAll('.content button.lineitem')];
  for (const row of rows) row.hidden = !row.textContent.toLowerCase().includes(filter.toLowerCase());
  const noMatch = $('#no-repo-match');
  if (noMatch) noMatch.hidden = rows.some(row => !row.hidden);
}

function discoveredView() {
  const choices = snapshot.peers.map(peer => [peer.key, peer.label]);
  const state = discovery.get(peerChoice);
  const known = snapshot.peers.find(peer => peer.key === peerChoice);
  return heading('Shared with me', 'Discover repositories a saved peer makes available to this device.',
    button('discover', discovering ? 'Discovering…' : 'Refresh', 'arrows-clockwise', 'btn', '', !known || discovering)) +
    (!choices.length ? box('Peers', empty('users', 'No saved peers', 'Add a peer and verify their identity to get started.', button('peer', 'Add peer', 'user-plus'))) :
      `<div class="stack"><div class="filterbar">${select('Discover from', 'discover-peer', [['', 'Choose a saved peer'], ...choices], peerChoice)}</div>
      ${known ? box(escape(known.label), (state?.error ? note(escape(state.error) + (state.items ? ' Showing earlier results.' : '')) : '') +
        (state?.items?.length ? state.items.map((item, index) => `<div class="lineitem row">${iconSvg('folder')}${summary(escape(item.name), escape(known.label + '/' + item.name))}
          ${button('copyClone:' + index, 'Copy clone command', 'copy')}${button('connectRemote:' + index, 'Connect', 'plugs-connected')}${button('cloneRemote:' + index, 'Clone')}</div>`).join('') :
          `<p class="panel-message">${discovering ? 'Connecting…' : state?.items ? 'This peer has shared no repositories with this device.' :
            state?.error ? 'Try again when the peer is sharing to this device.' : 'Select Refresh to discover repositories.'}</p>`),
      textButton('person:' + known.key, 'Peer details', 'arrow-right')) : ''}</div>`);
}

async function discover(key) {
  const peer = snapshot.peers.find(item => item.key === key);
  if (!peer || discovering) return;
  discovering = true;
  render();
  try {
    const result = await api('discover', { peer: peer.label });
    discovery.set(key, { items: result.repositories });
  } catch (error) {
    discovery.set(key, { items: discovery.get(key)?.items, error: error.message });
  } finally {
    discovering = false;
    render();
  }
}

function peersPage() {
  return heading('Peers', 'Saved identities and repository permissions.', button('peer', 'Add peer', 'user-plus', 'btn primary')) +
    `<div class="box">${snapshot.peers.map(peer => button('person:' + peer.key, avatar(peer.label) + summary(escape(peer.label), escape(peer.key)) +
      badge(snapshot.grants.filter(grant => grant.key === peer.key).length + ' grants') + iconSvg('caret-right'), '', 'lineitem', peer.label)).join('') ||
      empty('users', 'No saved peers', 'Add a verified peer identity to find their repositories.')}</div>`;
}

function receiptRow(receipt) {
  const ref = receipt.updates[0]?.reference || 'Ref update';
  return kv(pill(ref), escape(`${receipt.repository} · ${peerName(receipt.peer)} · ${receiptMode(receipt)} · ${showTime(receipt.time)}`),
    button('event:' + receipt.operation, 'Inspect', 'git-commit'));
}

function statusName(status) {
  return ({ denied: 'Denied', admitted: 'Admitted', unavailable: 'Unavailable',
    'project-read': 'Project read', 'inbox-read': 'Inbox read', project_read: 'Project read', inbox_read: 'Inbox read' })[String(status).toLowerCase()] || status;
}

function activityPage() {
  const entries = activity?.events || [];
  const receipts = activity?.receipts || [];
  const peerKeys = [...new Set(entries.concat(receipts).map(event => event.peer))];
  const repoNames = [...new Set(entries.concat(receipts).map(item => item.repository).filter(Boolean))].sort();
  const matchesPeer = item => activityPeer === 'all' || activityPeer === item.peer;
  const matchesRepo = item => activityRepo === 'all' || activityRepo === item.repository;
  const filteredEvents = entries.filter(item => matchesPeer(item) && matchesRepo(item) &&
    (activityKind === 'all' || activityKind === String(item.status).toLowerCase() || activityKind === 'connections'));
  const filteredReceipts = receipts.filter(item => matchesPeer(item) && matchesRepo(item) && ['all', 'push'].includes(activityKind));
  return heading('Incoming activity', 'Authenticated connections and confirmed updates received by this device.',
    icon('lookup', 'magnifying-glass', 'Find event by ID') + button('refreshActivity', 'Refresh', 'arrows-clockwise') + button('clear', 'Clear connections', 'trash')) +
    `<div class="filterbar">
    ${select('Event type', 'activity-kind', [['all', 'All events'], ['connections', 'Connections'], ['denied', 'Denied'], ['push', 'Confirmed updates']], activityKind)}
    ${select('Repository', 'activity-repo', [['all', 'All repositories'], ...repoNames.map(name => [name, name])], activityRepo)}
    ${select('Peer', 'activity-peer', [['all', 'All peers'], ...peerKeys.map(key => [key, peerName(key)])], activityPeer)}
    ${textButton('resetActivityFilters', 'Reset filters', 'arrow-counter-clockwise')}</div>
    ${activityError ? note(escape(activityError)) : ''}${activity?.dropped ? note(escape(`${activity.dropped} activity observations dropped.`)) : ''}
    ${box('Recent connections', filteredEvents.map(event => {
      const who = peerName(event.peer);
      const status = statusName(event.status);
      const text = event.repository || (event.count === 1 ? '1 connection attempt' : `${event.count} connection attempts`);
      return button('event:' + event.id, avatar(who) + `<div class="grow"><b>${escape(who)}</b><div class="caption">${escape(status)} · ${escape(text)}</div></div>
        <span class="state">${badge(status)}</span><span class="time">${escape(showTime(event.time))}</span>${iconSvg('caret-right')}`, '', 'feed', 'Inspect ' + who);
    }).join('') || empty('clock-counter-clockwise', 'No matching connections', 'New authenticated peers will appear here.'), count(filteredEvents.length))}
    <div class="space">${box('Confirmed updates', filteredReceipts.map(receiptRow).join('') || '<p class="panel-message">No matching updates.</p>', count(filteredReceipts.length))}</div>`;
}

function settingsPage() {
  const autostart = snapshot.service.autostart;
  const installed = autostart === true || autostart === 'enabled';
  return heading('Settings', 'This device only.', icon('refresh', 'arrows-clockwise', 'Refresh local state')) +
    `<div class="stack narrow">
      ${box('Identity', kv(escape(identityLabel()), escape(snapshot.identity?.key || 'Create a public identity to share or discover repositories.'), button('identity', 'View identity', 'fingerprint')))}
      ${box('Sharing service', kv(serviceLabel(), snapshot.repositories.length + ' registered repositories', button('service', 'Manage', 'gear-six')) +
          kv('Start at login', typeof autostart === 'string' ? escape(autostart) : installed ? 'Enabled' : 'Disabled',
            button(installed ? 'uninstall' : 'install', installed ? 'Uninstall service' : 'Install service')))}
      ${box('Tools', kv('Diagnostics', 'Inspect the installation or check a saved peer.', button('doctor', 'Run diagnostics', 'pulse')) +
          kv('JSON output', 'Preview structured local data.', button('json', 'Preview JSON', 'file-text')) +
          kv('Shell completions', 'Bash, Zsh and Fish.', button('shell', 'Choose a shell', 'terminal-window')))}
      ${box('Configuration', kv('Configuration file', escape(snapshot.config_path),
        icon('copy:' + snapshot.config_path, 'copy', 'Copy path') + button('edit', 'Edit in terminal', 'pencil-simple')))}
      ${box('Software', kv('git peer ' + escape(snapshot.version), 'Check for a newer release.', button('update', 'Check for updates', 'arrows-clockwise')))}
    </div>`;
}

const pages = {
  repos: repositoryList,
  remote: discoveredView,
  peers: peersPage,
  incoming: activityPage,
  settings: settingsPage,
  session: () => heading('Session log', 'Operations completed from this tab.') + box('Recent operations', session.map(entry =>
    kv(escape(entry.message), escape(entry.op))).join('') || empty('terminal-window', 'No operations yet', 'Completed changes will appear here.')),
};

const actions = [
  ['repos', 'Browse local repositories', 'git peer repo list', 'folders'],
  ['register', 'Register a repository', 'git peer repo add', 'folder-plus'],
  ['pin', 'Confirm a repository path', 'git peer repo pin', 'map-pin'],
  ['remove', 'Unregister a repository', 'git peer repo remove', 'folder-minus'],
  ['url', 'Repository links', 'git peer repo url', 'link'],
  ['identity', 'My identity', 'git peer id', 'fingerprint'],
  ['peers', 'View peers and grants', 'git peer list', 'users'],
  ['peer', 'Add a peer', 'git peer add', 'user-plus'],
  ['remote', 'Discover remote repositories', 'git peer repos', 'globe'],
  ['connect', 'Connect a Git remote', 'git peer add', 'plugs-connected'],
  ['grant', 'Grant repository access', 'git peer admit', 'key'],
  ['revoke', 'Revoke repository access', 'git peer revoke', 'lock'],
  ['incoming', 'Incoming activity', 'git peer activity', 'pulse'],
  ['lookup', 'Inspect event by ID', 'git peer activity show', 'magnifying-glass'],
  ['clear', 'Clear recent connections', 'git peer activity clear', 'trash'],
  ['service', 'Service status', 'git peer status', 'pulse'],
  ['serve', 'Serve in foreground', 'git peer serve', 'broadcast'],
  ['start', 'Start background service', 'git peer start', 'play'],
  ['stop', 'Stop service', 'git peer stop', 'stop'],
  ['install', 'Enable login startup', 'git peer install', 'power'],
  ['uninstall', 'Unregister service', 'git peer uninstall', 'power'],
  ['doctor', 'Run diagnostics', 'git peer doctor', 'pulse'],
  ['json', 'Preview structured output', 'git peer status --json', 'file-text'],
  ['shell', 'Set up shell completions', 'git peer completions', 'terminal-window'],
  ['edit', 'Edit configuration in terminal', 'git peer config edit', 'pencil-simple'],
  ['update', 'Check for updates', 'git peer upgrade --check', 'arrows-clockwise'],
  ['changes', 'Stage and commit changes', 'git add / git commit', 'git-diff'],
  ['history', 'Browse commit history', 'git log', 'clock-counter-clockwise'],
  ['branch', 'Switch branches', 'git switch', 'git-branch'],
  ['newbranch', 'Create a branch', 'git switch -c', 'plus'],
  ['fetch', 'Fetch remote refs', 'git fetch', 'arrow-down'],
  ['pull', 'Pull fast-forward only', 'git pull --ff-only', 'arrows-down-up'],
  ['push', 'Push a branch', 'git push', 'arrow-up'],
  ['mode', 'Confirm push destination', 'git peer push-mode', 'sliders-horizontal'],
  ['clone', 'Clone a repository', 'git clone', 'copy'],
  ['init', 'Initialize a repository', 'git init', 'folder-plus'],
];

function renderPalette(query = '') {
  const matches = actions.filter(([, label, example]) => (label + ' ' + example).toLowerCase().includes(query.toLowerCase()));
  $('.palette').innerHTML = matches.map(([action, label, example, glyph]) =>
    button(action, escape(label) + '<code>' + escape(example) + '</code>', glyph, 'cmd', label)).join('') ||
    '<p class="empty">No matching command</p>';
}

function requireConfig() {
  if (snapshot.config_error) throw new Error('Repair the git peer configuration before changing it.');
}

function expect(condition, message) {
  if (!condition) throw new Error(message);
}

function ownKey(identity) {
  const value = identity.trim();
  if (/^[0-9a-f]{64}$/i.test(value)) return value.toLowerCase();
  if (value.startsWith('git+iroh://')) {
    const key = new URL(value).hostname;
    if (/^[0-9a-f]{64}$/i.test(key)) return key.toLowerCase();
  }
  return snapshot.peers.find(peer => peer.label === value)?.key;
}

function confirmKey(key, intro) {
  return note(intro) + command(key) + input('Enter the complete verified public key', 'confirmed_key', '', { placeholder: 'Full public key' });
}

function assertKey(fields, key) {
  expect(fields.confirmed_key.trim().toLowerCase() === key.toLowerCase(), 'Enter the complete displayed key to confirm.');
  return key;
}

function grantOptions(repo) {
  return [['read', 'Read · Fetch only'], repo.bare ? ['write', 'Write · Update the bare server'] : ['push', 'Push · Submit to an inbox']];
}

function registerForm(repo) {
  requireConfig();
  show('Register repository',
    input('Local repository path', 'path', repo?.path || snapshot.checkout_root || snapshot.cwd || ''), 'Review path', async fields => {
      const preview = await api('register-preview', { path: fields.path });
      show('Confirm registration', command(preview.path) + input('Repository name', 'name', preview.name) +
        note(preview.bare ? 'This is a bare repository. Registration starts without readers.' : 'Registration starts without readers.'),
        'Register', async (data, revision) => {
          const result = await mutate('register', { path: preview.path, name: data.name,
            target_revision: preview.target_revision }, 'Repository registered', revision);
          await openRepo(result.name);
        });
    });
}

function registrationForm(action, repo) {
  requireConfig();
  const remove = action === 'remove';
  const options = snapshot.repositories.filter(item => remove || item.state === 'unpinned');
  expect(options.length, remove ? 'There are no registered repositories.' : 'There are no unconfirmed paths.');
  const selected = options.find(item => item.name === repo?.name) || options[0];
  const title = remove ? 'Stop sharing repository' : 'Confirm repository path';
  const label = remove ? 'Unregister repository' : 'Confirm path';
  show(title, select('Repository', 'name', options.map(item => [item.name, item.name + ' · ' + item.path]), selected.name) +
    note(remove ? 'All readers lose future access. The checkout and its files stay on disk.' : 'Verify the path is the intended checkout. Existing grants are preserved.') +
    check(remove ? 'Unregister the selected repository and remove its grants' : 'I verified the selected path'), label,
    (fields, revision) => mutate(action, { name: fields.name }, remove ? 'Repository unregistered' : 'Path confirmed', revision), remove ? 'danger' : 'primary');
}

function share(repo) {
  expect(repo?.url, 'Choose an available registered repository first.');
  show('Share ' + repo.name, command(repo.url) + note(snapshot.service.ready ?
    'Send this link to a peer who already has access.' : 'Start sharing when you want peers to connect. ' + textButton('start', 'Start sharing')) +
    button('grant', 'Grant access', 'user-plus'));
}

function identityForm() {
  if (!snapshot.identity) {
    requireConfig();
    show('Create an identity', note('Create a device key to share your public identity and connect to peers.'), 'Create identity', async (_, revision) => {
      await mutate('identity-create', {}, 'Identity created', revision);
      identityForm();
    });
    return;
  }
  const { key, url, label } = snapshot.identity;
  show('My identity', (label ? `<strong>${escape(label)}</strong>` : '') + command(url) +
    `<div class="stack"><strong>Public key</strong>${command(key)}</div>` +
    note('Ask the recipient to verify the full public key with you.') + button('identityName', 'Edit suggested name', 'pencil-simple'));
}

function savePeer() {
  requireConfig();
  show('Add peer', input('Identity link or public key', 'identity', '', { placeholder: 'git+iroh://…' }) +
    input('Local label', 'label'), 'Review identity', fields => {
      const key = ownKey(fields.identity);
      expect(key, 'Enter a git peer identity link or a complete public key.');
      show('Verify ' + fields.label, confirmKey(key, 'Verify the public key with its owner before saving it.'),
        'Save peer', (data, revision) => mutate('save-peer', { ...fields, confirmed_key: assertKey(data, key) }, 'Peer saved', revision));
    });
}

function changeGrant(repo, key, action = 'grant', event) {
  requireConfig();
  const validRepos = snapshot.repositories.filter(item => action === 'revoke' ?
    snapshot.grants.some(grant => grant.repo === item.name && (!key || key === grant.key)) : item.state === 'available');
  expect(validRepos.length, action === 'revoke' ? 'There are no matching grants.' : 'Register or confirm a repository first.');
  const selected = validRepos.find(item => item.name === repo?.name) || validRepos[0];
  if (!key || validRepos.length > 1 && !repo) {
    show(action === 'revoke' ? 'Revoke access' : event ? 'Admit from event' : 'Grant access',
      select('Repository', 'repo', validRepos.map(item => [item.name, item.name + ' · ' + item.path]), selected.name) +
      (key ? '' : action === 'revoke' ? select('Public key', 'identity', [...new Set(snapshot.grants.map(grant => grant.key))].map(item => [item, peerName(item) + ' · ' + item])) :
        input('Peer label, identity link or public key', 'identity', '', { placeholder: 'git+iroh://…' })),
      'Review access', fields => {
        const confirmed = key || ownKey(fields.identity);
        expect(confirmed, 'Enter a saved peer label, identity link or full key.');
        changeGrant(validRepos.find(item => item.name === fields.repo), confirmed, action, event);
      });
    return;
  }
  const label = peerName(key);
  const revoke = action === 'revoke';
  const known = snapshot.peers.some(peer => peer.key === key);
  const previous = snapshot.grants.find(grant => grant.repo === selected.name && grant.key === key);
  const title = revoke ? 'Revoke access' : previous ? 'Change access' : 'Grant access';
  show(title, `<div><strong>${escape(selected.name)}</strong><p class="break">${escape(selected.path)}</p></div>` +
    confirmKey(key, revoke ? 'This blocks future access. Existing copies stay with the peer.' :
      'This grants the device access to the entire repository history. Verify its full key before continuing.') +
    (!revoke ? select('Permission', 'mode', event ? grantOptions(selected).filter(([mode]) => mode !== 'write') : grantOptions(selected), 'read') +
      (!known ? input('Local peer label', 'label', '', { optional: !event }) : '') : ''),
    revoke ? 'Revoke access' : 'Save access', (fields, revision) => {
      const confirmed = assertKey(fields, key);
      if (revoke) return mutate('revoke', { repo: selected.name, key, confirmed_key: confirmed }, 'Access revoked', revision);
      const common = { repo: selected.name, mode: fields.mode, label: fields.label || undefined, confirmed_key: confirmed };
      return event ? mutate('admit-event', { ...common, event }, 'Access granted', revision) :
        mutate('grant', { ...common, identity: key }, previous ? 'Access updated' : `Access granted to ${known ? label : 'peer'}`, revision);
    }, revoke ? 'danger' : 'primary');
}

function person(key) {
  const label = peerName(key);
  const list = snapshot.grants.filter(grant => grant.key === key);
  const available = discovery.get(key)?.items;
  const saved = snapshot.peers.some(peer => peer.key === key);
  show(label, command(key) + box('Can read from me', list.map(grant =>
    kv(escape(grant.repo), modeName(grant.mode), button('repo:' + grant.repo, 'Open repository'))).join('') ||
    '<p class="panel-message">No access grants.</p>', textButton('grant:' + key, 'Grant access', 'user-plus')) +
    (saved ? box('Shares with me', available?.map(item => kv(escape(item.name), escape(item.url))).join('') ||
      '<p class="panel-message">Discover repositories on this device.</p>', textButton('discoverPeer:' + key, 'Discover', 'globe')) : ''));
}

function inspectEvent(event) {
  if (event.operation) {
    show(receiptMode(event) === 'Write' ? 'Direct write' : 'Branch submission', command(event.operation) +
      kv(escape(event.repository), escape(peerName(event.peer) + ' · ' + showTime(event.time))) + command(event.peer) +
      box('Confirmed ref updates', event.updates.map(update => kv(escape(update.reference),
        escape(update.old + ' → ' + update.new))).join('') +
        (event.omitted_updates ? `<p class="panel-message">${event.omitted_updates} additional updates omitted.</p>` : '')));
    return;
  }
  if (!event.id) throw new Error('The event is no longer available.');
  const denied = String(event.status).toLowerCase() === 'denied';
  show(statusName(event.status) + ' connection', kv(escape(peerName(event.peer)), escape(showTime(event.time) + ' · ' + event.count + ' attempts')) +
    note(denied ? 'The authenticated device did not have a grant. A handshake denial does not identify a repository or a requested operation.' :
      'Connection status records the initial admission decision.') + command(event.peer) + command(event.id) +
    (denied ? button('admitEvent:' + event.id, 'Review and admit', 'user-plus', 'btn primary') : ''));
}

async function findEvent(id) {
  const result = await api('activity-show', { event: id });
  return result.receipt || result.event || result;
}

function serviceDialog() {
  show('Sharing service', note(serviceLabel() + (snapshot.service.ready && snapshot.service.managed === false ? ' in a terminal.' : '')) +
    `<div class="row line">${snapshot.service.ready ? button('stop', 'Stop sharing', 'stop') : button('start', 'Start sharing', 'play', 'btn primary')}
      ${button('serve', 'Run in foreground', 'broadcast')}${button('settings', 'Settings', 'gear-six')}</div>`);
}

function manageService(action) {
  if (action !== 'stop' && action !== 'uninstall') requireConfig();
  const [title, body] = {
    start: ['Start sharing', 'Start the background listener for admitted peers.'],
    stop: ['Stop sharing', 'Stop the background listener. To stop a foreground listener, use Ctrl+C in its terminal.'],
    install: ['Install sharing service', 'Register the listener with your user service manager and start sharing at login.'],
    uninstall: ['Uninstall sharing service', 'Stop the listener and unregister it from your user service manager.'],
  }[action];
  show(title, note(body) + (['install', 'uninstall'].includes(action) ? check('Confirm the service change for this device') : ''), title,
    (_, revision) => mutate('service', { action, confirmed: true }, 'Service updated', revision));
}

function terminal(title, text, explanation) {
  show(title, note(explanation || 'Run this command in your terminal.') + command(text));
}

function connectForm(repo, identity = '') {
  requireConfig();
  show('Connect a remote', input('Shared repository link or peer/repository', 'identity', identity, { placeholder: 'git+iroh://…/repository' }) +
    input('Local checkout path', 'path', repo?.path || snapshot.checkout_root || '') +
    input('Remote name', 'label', '', { optional: true }), 'Review remote', async fields => {
      const data = { path: fields.path, identity: fields.identity, label: fields.label || undefined };
      const preview = await api('connect-preview', data);
      show('Connect ' + preview.label, command(preview.path) + command(preview.url) + command(preview.fetch_refspec) +
        confirmKey(preview.key, preview.attach ? 'This adds a Git remote. Confirm the full key with the repository host.' :
          'This remote already points to the repository. Confirm the full key with the repository host.'),
        'Connect', (form, revision) => mutate('connect', { ...data, path: preview.path, identity: preview.url, label: preview.label,
          confirmed_key: assertKey(form, preview.key), target_revision: preview.target_revision }, 'Remote connected', revision));
    });
}

function cloneForm(identity = '') {
  requireConfig();
  show('Clone repository',
    input('Shared repository link or peer/repository', 'identity', identity, { placeholder: 'git+iroh://…/repository' }) +
    input('New local directory', 'path', '', { placeholder: '/path/to/checkout' }) +
    note('Git clones into a new directory. You can register that checkout separately if you want to share it later.'),
    'Clone', async (fields, revision) => {
      const result = await mutate('clone', { path: fields.path, identity: fields.identity }, 'Repository cloned', revision);
      const selector = result.selector || result.path;
      rememberPath(result.path, false, selector);
      await openRepo(selector);
    });
}

function initForm() {
  requireConfig();
  show('Initialize and register', input('New or empty local directory', 'path') + input('Repository name', 'name', '', { optional: true }) +
    note('Git initializes the directory and registers it with no readers.'), 'Initialize and register', async (fields, revision) => {
      const result = await mutate('init', { path: fields.path, name: fields.name || undefined }, 'Repository initialized', revision);
      await openRepo(result.name);
    });
}

function verifiedCheckout() {
  expect(active && detail && selectRepo() && !detail.bare, 'Open a verified checkout in the repository sidebar.');
  return { repo: active, head: detail.head ?? null, expected_branch: detail.branch ?? null };
}

function gitRemoteDialog(action, index) {
  const { repo, head } = verifiedCheckout();
  const data = detail;
  const checkout = selectRepo();
  const pushing = action === 'push';
  const pulling = action === 'pull';
  const editMode = action === 'mode';
  const byPush = pushing || editMode;
  let remotes = data.remotes.filter(remote => byPush ? remote.push_url : remote.url);
  if (pulling) remotes = remotes.filter(remote => data.sync?.upstream?.startsWith(remote.name + '/'));
  if (!remotes.length && pulling) {
    return terminal('Pull fast-forward only', localCommand(checkout.path, 'pull --ff-only'),
      'This checkout needs an upstream on a peer remote to pull from this view.');
  }
  expect(remotes.length, 'Connect a peer repository first.');
  const chosen = data.remotes[index] && remotes.includes(data.remotes[index]) ? data.remotes[index] : remotes[0];
  const title = ({ push: 'Push branch', pull: 'Pull fast-forward only', fetch: 'Fetch remote refs', mode: 'Confirm push mode' })[action];
  const target = remote => byPush ? remote.push_url : remote.url;
  const descriptions = {
    auto: 'Automatic · The host selects Inbox or Write on the first push. Git remembers that destination.',
    inbox: 'Inbox · Push submits the branch to your inbox on the host.',
    direct: 'Write · Push updates a branch on the host’s bare repository.',
  };
  if (pushing || pulling) expect(data.branch && head, 'Check out a branch with at least one commit first.');
  show(title, select('Remote', 'remote', remotes.map(remote => [remote.name, remote.name + ' · ' + remote.peer]), chosen.name) +
    '<div id="remote-target"></div>' +
    (editMode ? select('Destination', 'mode', [['', 'Choose a destination'], ['inbox', 'Inbox · Submit a branch'], ['direct', 'Write · Update the bare server']],
      chosen.mode || '') + check('I verified the repository and destination with its host') : ''),
    ({ push: 'Push', pull: 'Pull', fetch: 'Fetch', mode: 'Save destination' })[action], async (fields, revision) => {
      const remote = remotes.find(item => item.name === fields.remote);
      const common = { repo, remote: remote.name, url: target(remote) };
      if (editMode) return mutate('git-mode', { ...common, mode: fields.mode }, 'Push mode saved', revision);
      const args = action === 'fetch' ? common : { ...common, head, branch: data.branch };
      if (pushing) args.expected_mode = remote.mode ?? null;
      const result = await mutate('git-' + action, args, ({
        fetch: 'Remote refs fetched', pull: 'Pull completed', push: 'Push completed',
      })[action], revision);
      if (pushing && result.mode === 'direct') {
        lastDirectPush.set(checkout.path, { remote: remote.name, branch: data.branch, tip: result.tip });
        render();
      }
    });
  const renderTarget = remote => {
    const current = modeFor(remote);
    $('#remote-target').innerHTML = command(target(remote)) +
      (pushing ? note(escape(data.branch) + ' · ' + descriptions[current]) + textButton('mode:' + data.remotes.indexOf(remote), 'Confirm push mode', 'sliders-horizontal') :
        editMode ? note(descriptions[current]) : pulling ? note('Git will integrate your upstream by fast-forward only.') : '');
  };
  renderTarget(chosen);
  dialog.querySelector('[name=remote]').onchange = event => {
    const remote = remotes.find(item => item.name === event.target.value);
    renderTarget(remote);
    if (editMode) {
      dialog.querySelector('[name=mode]').value = remote.mode || '';
      dialog.querySelector('[name=confirm]').checked = false;
    }
  };
}

function switchBranch(branch = '', create = false) {
  const checkout = verifiedCheckout();
  if (create) {
    show('Create branch', input('Branch name', 'branch') + note('Create and switch to the new branch.'), 'Create branch',
      (fields, revision) => mutate('git-switch', { ...checkout, branch: fields.branch, create: true }, 'Branch created', revision));
    return;
  }
  if (branch) {
    show('Switch branch', note('Switch to ' + escape(branch) + '.'), 'Switch branch',
      (_, revision) => mutate('git-switch', { ...checkout, branch, create: false }, 'Branch switched', revision));
    return;
  }
  show('Switch branch', select('Local branch', 'branch',
    detail.branches.map(item => [item.name, item.name]), detail.branch || '') + textButton('newbranch', 'Create branch', 'plus'),
    'Switch branch', (fields, revision) => mutate('git-switch', { ...checkout, branch: fields.branch, create: false }, 'Branch switched', revision));
}

async function stageFile(index, stage) {
  const checkout = verifiedCheckout();
  const file = detail.files[index];
  expect(file, 'Select a changed file.');
  return mutate('git-stage', { ...checkout, expected_index: detail.index_revision, path: file.path, stage },
    stage ? 'File staged' : 'File unstaged');
}

function diagnostics() {
  show('Run diagnostics', select('Target', 'peer', [['local', 'This device'], ...snapshot.peers.map(peer => [peer.label, peer.label])], 'local'),
    'Run diagnostics', async fields => {
      const result = await api('doctor', { peer: fields.peer === 'local' ? undefined : fields.peer });
      show('Diagnostics', box('Checks', result.checks.map(entry => kv(escape(entry.section), escape(entry.message),
        entry.commands?.map(value => icon('copy:' + value, 'copy', 'Copy suggested command')).join('') || '')).join('')));
    });
}

function structuredOutput() {
  show('Preview JSON', select('Output', 'output', [['snapshot', 'Local snapshot'], ['activity', 'Activity']], 'snapshot'),
    'Preview', async fields => {
      const result = await api(fields.output);
      show('Structured output', command(JSON.stringify(result, null, 2)));
    });
}

function completions() {
  show('Shell completions', select('Shell', 'shell', ['bash', 'zsh', 'fish'].map(shell => [shell, shell]), 'zsh'),
    'Generate', async fields => {
      const { script } = await api('completion', { shell: fields.shell });
      show(fields.shell + ' completions', command('git peer completions ' + fields.shell) +
        `<label>Generated script<textarea readonly rows="10">${escape(script)}</textarea></label>` +
        button('copy:' + script, 'Copy script', 'copy'));
    });
}

function updateCheck() {
  show('Check for updates', note('Contact GitHub to check the latest release.'), 'Check for updates', async () => {
    const result = await api('update-check');
    show('Software update', note(result.available ? `Version ${escape(result.latest)} is available. You have ${escape(result.current)}.` :
      `You have ${escape(result.current)}. The latest release is ${escape(result.latest)}.`) +
      (result.available ? command('git peer upgrade') : ''));
  });
}

async function act(action) {
  const cut = action.indexOf(':');
  const op = cut < 0 ? action : action.slice(0, cut);
  const arg = cut < 0 ? '' : action.slice(cut + 1);
  const repo = selectRepo();
  const index = arg === '' ? undefined : Number(arg);
  if (op === 'copy') {
    try {
      await navigator.clipboard.writeText(arg);
      toast('Copied');
    } catch {
      show('Copy manually', `<textarea readonly aria-label="Text to copy">${escape(arg)}</textarea>`);
    }
    return;
  }
  if (Object.hasOwn(pages, op)) return go(op);
  if (tabs.some(([key]) => key === op)) {
    expect(repo, 'Open a repository first.');
    return go(op);
  }
  switch (op) {
    case 'menu': return $('aside').classList.toggle('open');
    case 'close': return dialog.close();
    case 'repo': return openRepo(arg);
    case 'refresh': await refresh(); return toast('Local state refreshed');
    case 'palette':
      show('Commands', '<input type="search" id="find-command" placeholder="Search actions or commands…" aria-label="Search commands"><div class="palette"></div>');
      return renderPalette();
    case 'addmenu':
      return show('Add repository', button('register', 'Register an existing repository', 'folder-plus', 'nav') +
        button('clone', 'Clone a peer repository', 'copy', 'nav') + button('init', 'Initialize and register', 'plus', 'nav'));
    case 'more':
      return show(repo?.name || 'Repository', (detail && !detail.bare ? button('newbranch', 'Create branch', 'plus', 'nav') : '') +
        button('connect', 'Connect a peer remote', 'plugs-connected', 'nav') +
        (repo?.registered ? button('remove', 'Stop sharing', 'folder-minus', 'nav') : button('registerHere', 'Register checkout', 'folder-plus', 'nav')) +
        button('session', 'Session log', 'terminal-window', 'nav'));
    case 'identity': return identityForm();
    case 'identityName':
      requireConfig();
      return show('Suggested identity name', input('Name', 'name', snapshot.identity?.label || '', { optional: true }), 'Save name',
        (fields, revision) => mutate('identity-name', { name: fields.name.trim() || null }, 'Identity name saved', revision));
    case 'peer': return savePeer();
    case 'person': return person(arg);
    case 'register': return registerForm();
    case 'registerHere': return registerForm(repo);
    case 'pin':
    case 'remove': return registrationForm(op, tabs.some(([key]) => key === page) ? repo : null);
    case 'share': return share(repo);
    case 'url':
      return show('Repository links', snapshot.repositories.filter(item => item.url).map(item =>
        `<strong>${escape(item.name)}</strong>` + command(item.url)).join('') || note('Create an identity and register a repository to get a share link.'));
    case 'grant':
    case 'permission':
    case 'revoke': return changeGrant(tabs.some(([key]) => key === page) ? repo : null, arg || undefined, op);
    case 'discover': return discover(peerChoice);
    case 'discoverPeer':
      peerChoice = arg;
      await go('remote');
      return discover(arg);
    case 'cloneRemote':
    case 'connectRemote':
    case 'copyClone': {
      const target = discovery.get(peerChoice)?.items?.[index];
      expect(target, 'Refresh the discovery results.');
      if (op === 'cloneRemote') return cloneForm(target.url);
      if (op === 'connectRemote') return connectForm(undefined, target.url);
      return act('copy:git clone -- ' + shellQuote(target.url));
    }
    case 'connect': return connectForm(repo);
    case 'clone': return cloneForm();
    case 'init': return initForm();
    case 'service': return serviceDialog();
    case 'start':
    case 'stop':
    case 'install':
    case 'uninstall': return manageService(op);
    case 'serve': return terminal('Serve in foreground', 'git peer serve', 'Run this command in the terminal where you want the foreground listener to run.');
    case 'edit': return terminal('Edit configuration', 'git peer config edit');
    case 'doctor': return diagnostics();
    case 'json': return structuredOutput();
    case 'shell': return completions();
    case 'update': return updateCheck();
    case 'refreshActivity': await loadActivity(); return render();
    case 'resetActivityFilters': activityKind = activityRepo = activityPeer = 'all'; return render();
    case 'lookup':
      return show('Inspect event by ID', input('Full event ID or prefix of at least eight characters', 'event'), 'Inspect',
        async fields => inspectEvent(await findEvent(fields.event)));
    case 'event': return inspectEvent(await findEvent(arg));
    case 'admitEvent': {
      const event = await findEvent(arg);
      return changeGrant(null, event.peer, 'grant', event.id);
    }
    case 'clear':
      requireConfig();
      return show('Clear recent connections', note('Forget recent connection observations. Push receipts, contacts and grants are retained.'), 'Clear connections',
        (_, revision) => mutate('activity-clear', {}, 'Recent connections cleared', revision), 'danger');
    case 'file':
      fileIndex = index;
      stagedDiff = true;
      await loadDiff();
      return render();
    case 'diffMode':
      stagedDiff = !stagedDiff;
      await loadDiff();
      return render();
    case 'stage': return stageFile(index, !detail.files[index].staged);
    case 'stageAll':
    case 'unstageAll':
      return mutate('git-stage', { ...verifiedCheckout(), expected_index: detail.index_revision, stage: op === 'stageAll' },
        op === 'stageAll' ? 'Changes staged' : 'Changes unstaged');
    case 'commit': {
      expect(draft.trim(), 'Enter a commit message.');
      await mutate('git-commit', { ...verifiedCheckout(), expected_index: detail.index_revision, message: draft }, 'Commit created');
      draft = '';
      return render();
    }
    case 'commitDetail': {
      const entry = detail?.history[index];
      expect(entry, 'Choose a commit first.');
      const result = await api('git-commit-detail', { repo: active, oid: entry.oid });
      return show(entry.subject || 'Commit', kv(escape(entry.author), escape(showTime(entry.time))) + command(entry.oid) +
        (result.truncated ? note('The diff was shortened to fit this view.') : '') + formatDiff(result.diff));
    }
    case 'remoteInfo': {
      const remote = detail?.remotes[index];
      expect(remote, 'Choose a remote first.');
      const upstream = detail.sync?.upstream;
      const comparison = upstream?.startsWith(remote.name + '/') ?
        localCommand(repo.path, 'log --oneline ' + shellQuote('HEAD..refs/remotes/' + upstream) + ' --') : '';
      return show(remote.name, (remote.url ? command(remote.url) : '') +
        (remote.push_url && remote.push_url !== remote.url ? '<strong>Push URL</strong>' + command(remote.push_url) : '') +
        badge(modeName(modeFor(remote))) + `<div class="row line">
        ${remote.url ? button('fetch:' + index, 'Fetch', 'arrow-down') : ''}
        ${remote.push_url ? button('push:' + index, 'Push', 'arrow-up') + button('mode:' + index, 'Confirm push mode', 'sliders-horizontal') : ''}</div>` +
        (remote.url ? '<strong>Fetch in terminal</strong>' + command(localCommand(repo.path, 'fetch -- ' + shellQuote(remote.name))) : '') +
        (comparison ? '<strong>Compare with upstream</strong>' + command(comparison) : ''));
    }
    case 'fetch':
    case 'pull':
    case 'push':
    case 'mode': return gitRemoteDialog(op, index);
    case 'branch': return switchBranch();
    case 'newbranch': return switchBranch('', true);
    case 'switch': return switchBranch(arg);
    case 'ownTip': {
      const submission = detail?.last_submission;
      expect(submission, 'There is no recorded submission for this checkout.');
      return show('Fetch submitted tip', note('Fetch the submitted tip into FETCH_HEAD.') + command(submission.reference) + command(submission.tip), 'Fetch tip',
        (_, revision) => mutate('git-own-tip', { repo: active, ...submission }, 'Submitted tip fetched', revision));
    }
    case 'terminalGit':
      return terminal('Open in terminal', 'cd ' + shellQuote(repo.path), 'Run native Git from this checkout.');
    default: throw new Error('Choose a supported action.');
  }
}

document.addEventListener('click', event => {
  const button = event.target.closest('[data-a]');
  const openSidebar = $('aside.open');
  if (button) {
    if (button.dataset.a !== 'menu') openSidebar?.classList.remove('open');
    act(button.dataset.a).catch(fail);
  } else if (event.target === dialog) {
    dialog.close();
  } else if (!event.target.closest('aside')) {
    openSidebar?.classList.remove('open');
  }
});

document.addEventListener('input', event => {
  const target = event.target;
  if (target.id === 'draft') draft = target.value;
  if (target.id === 'find-command') renderPalette(target.value);
  if (target.id === 'repo-filter') {
    filter = target.value;
    filterRepos();
  }
});

document.addEventListener('change', event => {
  const target = event.target;
  if (target.dataset.stage !== undefined) {
    stageFile(Number(target.dataset.stage), target.checked).catch(error => {
      render();
      fail(error);
    });
  } else if (target.name === 'discover-peer') {
    peerChoice = target.value;
    render();
    if (peerChoice) discover(peerChoice).catch(fail);
  } else if (target.name.startsWith('activity-')) {
    if (target.name === 'activity-kind') activityKind = target.value;
    if (target.name === 'activity-repo') activityRepo = target.value;
    if (target.name === 'activity-peer') activityPeer = target.value;
    render();
  }
});

dialog.addEventListener('submit', event => {
  event.preventDefault();
  const find = $('#find-command');
  if (find) {
    $('.palette button')?.click();
    return;
  }
  const callback = dialogAction;
  const trigger = dialog.querySelector('button[type=submit]');
  if (!callback || !trigger || trigger.disabled) return;
  if (snapshot.revision !== dialogRevision) {
    fail(new Error('Local state changed. Reopen this action and verify the current details.'));
    return;
  }
  trigger.disabled = true;
  $('#err').textContent = '';
  Promise.resolve().then(() => callback(Object.fromEntries(new FormData(event.target)), dialogRevision)).catch(fail)
    .finally(() => { trigger.disabled = false; });
});

document.addEventListener('keydown', event => {
  if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'k' && snapshot) {
    event.preventDefault();
    act('palette').catch(fail);
  }
});

window.addEventListener('focus', async () => {
  if (!snapshot || busy || syncing) return;
  syncing = true;
  try {
    await refresh();
  } catch (error) {
    toast(error.message);
  } finally {
    syncing = false;
  }
});

async function start() {
  try {
    expect(secret, 'Open a new session with git peer ui.');
    ({ token } = await request('/bootstrap', { secret }));
    await refresh();
  } catch (error) {
    $('#app').innerHTML = `<main class="content">${heading('git peer', 'The local session could not be opened.')}${note(escape(error.message))}</main>`;
  }
}
start();
