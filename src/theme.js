import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';

// Light / dark mode for this window. The saved setting lives in Rust; the copy
// in localStorage exists only so the one-line script in each page's <head> can
// apply it before the first paint, instead of flashing the wrong mode.
export function applyTheme(dark) {
  const theme = dark ? 'dark' : 'light';
  document.documentElement.dataset.theme = theme;
  localStorage.setItem('theme', theme);
}

// Wording that differs on Linux: <span data-linux="Linux text">Windows text</span>
if (navigator.userAgent.includes('Linux')) {
  document.querySelectorAll('[data-linux]').forEach(el => { el.textContent = el.dataset.linux; });
}

invoke('get_dark_mode').then(applyTheme).catch(() => {});
listen('theme-changed', ({ payload }) => applyTheme(payload));
