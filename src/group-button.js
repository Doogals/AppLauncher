import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';

// One group button, shared by the widget bar and detached groups.
//
// When every item of the group is open (Rust checks once a second, however the
// apps were opened) a red X covers the button (styles.css, .is-open)
// and clicking it closes the group instead.

let openGroups = new Set();

// A click this soon after the button changed was aimed at the old button.
const FLIP_GUARD_MS = 700;

export function fillGroupButton(btn, group) {
  btn.dataset.groupId = group.id;
  btn.dataset.groupName = group.name;
  btn.innerHTML = `<span class="icon">${group.icon}</span><span class="label">${group.name}</span>`;
  paint(btn);
}

function paint(btn) {
  const open = openGroups.has(btn.dataset.groupId);
  const was = btn.classList.contains('is-open');
  btn.classList.toggle('is-open', open);
  btn.title = open ? `Everything in ${btn.dataset.groupName} is open. Click to close it all.` : '';
  if (open !== was) btn.dataset.flippedAt = Date.now();
}

export function clickGroupButton(btn) {
  if (Date.now() - Number(btn.dataset.flippedAt || 0) < FLIP_GUARD_MS) return;
  const groupId = btn.dataset.groupId;
  const command = btn.classList.contains('is-open') ? 'close_group_apps' : 'launch_group';
  invoke(command, { groupId }).catch(e => console.error(`${command} failed:`, e));
}

// Repaints every button in the page when the set of open groups changes.
// The button never changes size, so no window needs re-fitting.
export async function trackOpenGroups() {
  const apply = (ids) => {
    openGroups = new Set(ids);
    document.querySelectorAll('.group-btn[data-group-id]').forEach(paint);
  };
  await listen('open-groups-changed', ({ payload }) => apply(payload));
  const now = await invoke('get_open_groups').catch(() => []);
  if (now.length) apply(now);
}
