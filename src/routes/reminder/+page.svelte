<script lang="ts">
  import '../../app.css';
  import { onMount } from 'svelte';
  import {
    getReminderState,
    getSettings,
    getThemes,
    getTimerState,
    onReminderUpdated,
    onSettingsChanged,
    onThemesChanged,
    timerToggle,
  } from '$lib/ipc';
  import { settings } from '$lib/stores/settings';
  import { applyTheme } from '$lib/stores/theme';
  import { setLocale } from '$lib/locale.svelte.js';
  import { resolveThemeName } from '$lib/utils/theme';
  import { isMac } from '$lib/utils/platform';
  import { getCurrentWebviewWindow } from '@tauri-apps/api/webviewWindow';
  import type { UnlistenFn } from '@tauri-apps/api/event';
  import type { ReminderPayload } from '$lib/types';
  import * as m from '$paraglide/messages.js';
  import { info, error as logError } from '@tauri-apps/plugin-log';

  let reminder = $state<ReminderPayload>({
    round_type: 'short-break',
    previous_round_type: 'work',
    duration_secs: 300,
    auto_started: false,
  });

  const isBreak = $derived(
    reminder.round_type === 'short-break' || reminder.round_type === 'long-break'
  );
  const afterBreak = $derived(
    reminder.previous_round_type === 'short-break' || reminder.previous_round_type === 'long-break'
  );

  const accentColor = $derived(
    reminder.round_type === 'work'
      ? 'var(--color-focus-round)'
      : reminder.round_type === 'short-break'
        ? 'var(--color-short-round)'
        : 'var(--color-long-round)'
  );

  const roundBadge = $derived(
    reminder.round_type === 'work'
      ? m.round_label_work()
      : reminder.round_type === 'short-break'
        ? m.round_label_short_break()
        : m.round_label_long_break()
  );

  const durationText = $derived.by(() => {
    const mins = Math.floor(reminder.duration_secs / 60);
    const secs = reminder.duration_secs % 60;
    return `${String(mins).padStart(2, '0')}:${String(secs).padStart(2, '0')}`;
  });

  const heading = $derived(
    isBreak
      ? m.reminder_break_title()
      : afterBreak
        ? m.reminder_work_title()
        : m.reminder_work_next_title()
  );

  const subtitle = $derived(
    reminder.round_type === 'short-break'
      ? m.notification_short_break_body()
      : reminder.round_type === 'long-break'
        ? m.notification_long_break_body()
        : afterBreak
          ? m.notification_work_body()
          : m.notification_work_start_body()
  );

  const startLabel = $derived(
    isBreak ? m.reminder_btn_start_break() : m.reminder_btn_start_focus()
  );

  async function dismiss() {
    await getCurrentWebviewWindow().close();
  }

  async function startAndDismiss() {
    try {
      const snap = await getTimerState();
      if (!snap.is_running && !snap.is_paused) {
        await timerToggle();
      }
    } catch (e) {
      await logError(`[reminder] failed to start next round: ${e}`);
    }
    await getCurrentWebviewWindow().close();
  }

  function handleKeydown(e: KeyboardEvent) {
    if (e.key === 'Escape') {
      e.preventDefault();
      dismiss();
    } else if (e.key === 'Enter' || e.key === ' ') {
      e.preventDefault();
      if (reminder.auto_started) {
        dismiss();
      } else {
        startAndDismiss();
      }
    }
  }

  onMount(() => {
    const cleanups: UnlistenFn[] = [];
    document.addEventListener('keydown', handleKeydown);
    cleanups.push(() => document.removeEventListener('keydown', handleKeydown));

    (async () => {
      try {
        const [s, themes, initial] = await Promise.all([
          getSettings(),
          getThemes(),
          getReminderState(),
        ]);
        settings.set(s);
        setLocale(s.language);
        if (initial) reminder = initial;

        const osDark = window.matchMedia('(prefers-color-scheme: dark)').matches;
        const activeTheme = themes.find((t) => t.name === resolveThemeName(s, osDark)) ?? themes[0];
        if (activeTheme) applyTheme(activeTheme);

        const win = getCurrentWebviewWindow();
        await win.show();
        await win.setFocus();
        await info(`[reminder] shown round=${reminder.round_type}`);
      } catch (e) {
        await logError(`[reminder] initialization failed: ${e}`);
      }

      const mq = window.matchMedia('(prefers-color-scheme: dark)');
      const mqListener = async (e: MediaQueryListEvent) => {
        if ($settings.theme_mode !== 'auto') return;
        const allThemes = await getThemes();
        const t = allThemes.find((th) => th.name === resolveThemeName($settings, e.matches));
        if (t) applyTheme(t);
      };
      mq.addEventListener('change', mqListener);
      cleanups.push(() => mq.removeEventListener('change', mqListener));

      cleanups.push(
        await onReminderUpdated((payload) => {
          reminder = payload;
        }),
        await onSettingsChanged(async (updated) => {
          const prevMode = $settings.theme_mode;
          const prevLight = $settings.theme_light;
          const prevDark = $settings.theme_dark;
          const prevLanguage = $settings.language;
          settings.set(updated);
          if (updated.language !== prevLanguage) {
            setLocale(updated.language);
          }
          if (
            updated.theme_mode !== prevMode ||
            updated.theme_light !== prevLight ||
            updated.theme_dark !== prevDark
          ) {
            const allThemes = await getThemes();
            const dark = window.matchMedia('(prefers-color-scheme: dark)').matches;
            const t = allThemes.find((th) => th.name === resolveThemeName(updated, dark));
            if (t) applyTheme(t);
          }
        }),
        await onThemesChanged((updated) => {
          const dark = window.matchMedia('(prefers-color-scheme: dark)').matches;
          const current =
            updated.find((t) => t.name === resolveThemeName($settings, dark)) ?? updated[0];
          if (current) applyTheme(current);
        })
      );
    })();

    return () => {
      for (const fn of cleanups) fn();
    };
  });
</script>

<div class="reminder-window" style="--round-accent: {accentColor}">
  <div class="accent-bar"></div>

  <nav class="titlebar" class:macos={isMac} data-tauri-drag-region>
    <span class="badge">
      <span class="dot"></span>
      <span>{roundBadge}</span>
      <span class="sep">·</span>
      <span class="dur">{durationText}</span>
    </span>
    {#if !isMac}
      <button class="btn-close" onclick={dismiss} aria-label="Close">
        <svg width="11" height="11" viewBox="0 0 12 12">
          <line
            x1="1"
            y1="1"
            x2="11"
            y2="11"
            stroke="currentColor"
            stroke-width="1.5"
            stroke-linecap="round"
          />
          <line
            x1="11"
            y1="1"
            x2="1"
            y2="11"
            stroke="currentColor"
            stroke-width="1.5"
            stroke-linecap="round"
          />
        </svg>
      </button>
    {/if}
  </nav>

  <main class="content">
    <h1 class="heading">{heading}</h1>
    <p class="subtitle">{subtitle}</p>
  </main>

  <footer class="actions">
    {#if reminder.auto_started}
      <button class="btn primary" onclick={dismiss}>{m.reminder_btn_dismiss()}</button>
    {:else}
      <button class="btn secondary" onclick={dismiss}>{m.reminder_btn_dismiss()}</button>
      <button class="btn primary" onclick={startAndDismiss}>{startLabel}</button>
    {/if}
  </footer>
</div>

<style>
  .reminder-window {
    width: 100%;
    height: 100vh;
    display: flex;
    flex-direction: column;
    background: var(--color-background);
    color: var(--color-foreground);
    border: 1px solid color-mix(in oklch, var(--color-foreground) 12%, transparent);
    overflow: hidden;
    animation: app-fade-in 0.18s ease both;
  }

  .accent-bar {
    height: 3px;
    width: 100%;
    background: var(--round-accent);
    flex-shrink: 0;
  }

  .titlebar {
    height: 40px;
    display: flex;
    align-items: center;
    justify-content: center;
    position: relative;
    padding: 0 12px;
    flex-shrink: 0;
  }

  .titlebar.macos {
    padding-left: 72px;
    padding-right: 72px;
  }

  .badge {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    font-size: 0.72rem;
    font-weight: 600;
    letter-spacing: 0.06em;
    text-transform: uppercase;
    color: var(--color-foreground-darker, var(--color-foreground));
    pointer-events: none;
  }

  .dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: var(--round-accent);
  }

  .sep {
    opacity: 0.45;
  }

  .dur {
    font-family: 'Mona Sans Mono', monospace;
    opacity: 0.85;
  }

  .btn-close {
    position: absolute;
    right: 8px;
    background: none;
    border: none;
    cursor: pointer;
    color: var(--color-foreground-darker, var(--color-foreground));
    display: flex;
    align-items: center;
    justify-content: center;
    width: 26px;
    height: 26px;
    border-radius: 4px;
    transition:
      color 0.15s,
      background 0.15s;
  }

  .btn-close:hover {
    color: var(--color-background);
    background: var(--color-focus-round);
  }

  .content {
    flex: 1;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    text-align: center;
    padding: 4px 28px 12px;
    gap: 8px;
  }

  .heading {
    font-size: 1.25rem;
    font-weight: 700;
    letter-spacing: 0.01em;
    color: var(--color-foreground);
    line-height: 1.3;
  }

  .subtitle {
    font-size: 0.84rem;
    line-height: 1.5;
    color: var(--color-foreground-darker, var(--color-foreground));
    opacity: 0.85;
    max-width: 310px;
  }

  .actions {
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 10px;
    padding: 0 24px 22px;
    flex-shrink: 0;
  }

  .btn {
    border-radius: 6px;
    font-size: 0.84rem;
    font-weight: 600;
    letter-spacing: 0.02em;
    padding: 8px 20px;
    cursor: pointer;
    border: 1px solid transparent;
    transition:
      opacity 0.15s,
      background 0.15s,
      border-color 0.15s,
      transform 0.1s;
  }

  .btn:active {
    transform: scale(0.98);
  }

  .btn.primary {
    background: var(--round-accent);
    color: #ffffff;
  }

  .btn.primary:hover {
    opacity: 0.9;
  }

  .btn.secondary {
    background: var(--color-hover);
    color: var(--color-foreground);
    border-color: color-mix(in oklch, var(--color-foreground) 15%, transparent);
  }

  .btn.secondary:hover {
    background: color-mix(in oklch, var(--color-foreground) 16%, transparent);
  }
</style>
