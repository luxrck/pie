'use strict';
const { invoke, Channel } = window.__TAURI__.core;
const $ = id => document.getElementById(id);
const field = $('task'), mic = $('mic'), stop = $('stop'), transcript = $('transcript');
const windows = /Windows/.test(navigator.userAgent);
let run = null, voice = null, serial = 0;

function render() {
  field.placeholder = run ? '补充或修正任务' : '控制电脑';
  field.setAttribute('aria-label', field.placeholder);
  field.readOnly = !!voice;
  stop.hidden = !run;
  stop.disabled = !!run?.stopping;
  $('send').hidden = !!voice || !field.value.trim() || !!run?.stopping;
  mic.setAttribute('aria-pressed', String(!!voice));
  mic.title = voice ? '结束听写' : '语音输入';
  mic.setAttribute('aria-label', mic.title);
  transcript.hidden = !voice || !field.value;
}

function result(text) {
  const box = $('answer');
  box.textContent = text;
  box.scrollTop = 0;
  if (box.parentElement.hidden === !text) return;
  box.parentElement.hidden = !text;
  invoke('resize', { expanded: !!text }).catch(console.error);
}

// A correction can race with the final answer. Keep it editable until the
// worker confirms that the core consumed it, even during another dictation.
function restore(messages) {
  if (!messages.length) return;
  if (voice) voice.unsent.push(...messages);
  else field.value = [...messages, field.value].filter(Boolean).join(' ');
}

function finish(task, event) {
  if (run !== task) return;
  if (event.state === 'step') {
    stop.title = '第 ' + event.step + ' 步 · 停止任务 (Esc)';
    return;
  }
  if (event.state === 'steered') {
    task.pending.shift();
    return;
  }
  run = null;
  restore(task.pending.map(message => message.text));
  result(event.text || '');
  render();
}

field.oninput = render;
document.querySelector('form').onsubmit = async event => {
  event.preventDefault();
  const text = field.value.trim();
  if (voice || !text || run?.stopping) return;
  result('');
  field.value = '';
  field.focus();
  if (run) {
    const task = run;
    const correction = { text };
    task.pending.push(correction);
    render();
    try {
      await invoke('steer', { text });
    } catch (e) {
      if (task !== run) return;
      task.pending = task.pending.filter(message => message !== correction);
      restore([text]);
      result(String(e));
      render();
    }
    return;
  }
  const events = new Channel();
  const task = run = { pending: [] };
  events.onmessage = event => finish(task, event);
  stop.title = '停止任务 (Esc)';
  render();
  try {
    await invoke('submit', { text, events });
  } catch (e) {
    task.pending.unshift({ text });
    finish(task, { state: 'error', text: String(e) });
  }
};

stop.onclick = () => {
  if (!run || run.stopping) return;
  run.stopping = true;
  render();
  invoke('stop').catch(e => {
    if (run) run.stopping = false;
    result(String(e));
    render();
  });
};
$('dismiss').onclick = () => { result(''); field.focus(); };

function showVoice(before, after) {
  transcript.firstElementChild.textContent = before;
  transcript.lastElementChild.textContent = after;
  field.value = before + after;
  render();
  transcript.scrollLeft = Math.max(0, transcript.querySelector('i').offsetLeft - transcript.clientWidth + 8);
  field.setSelectionRange(before.length, before.length);
}

function endVoice(v, cancel) {
  if (v !== voice) return;
  voice = null;
  if (cancel) field.value = v.original;
  restore(v.unsent);
  render();
  field.focus();
  if (cancel && !v.unsent.length) field.setSelectionRange(v.start, v.end);
}

mic.onclick = async () => {
  field.focus();
  result('');
  if (windows) {
    await invoke('dictate').catch(e => result(String(e)));
    return;
  }
  if (voice) {
    const v = voice;
    await invoke('dictation_stop', { id: v.id, cancel: false }).catch(e => {
      endVoice(v, false);
      result(String(e));
    });
    return;
  }
  const v = voice = { id: ++serial, unsent: [], original: field.value, start: field.selectionStart, end: field.selectionEnd };
  const before = v.original.slice(0, v.start);
  showVoice(before, v.original.slice(v.start));
  const events = new Channel();
  events.onmessage = ({ state, text }) => {
    if (v !== voice) return;
    if (state === 'error') {
      endVoice(v, false);
      result(text);
    } else if (state === 'partial' || state === 'final') {
      if (text) showVoice(before + text, v.original.slice(v.end));
      if (state === 'final') endVoice(v, false);
    }
  };
  try {
    await invoke('dictation_start', { id: v.id, events });
  } catch (e) {
    endVoice(v, true);
    result(String(e));
  }
};

document.addEventListener('keydown', e => {
  if (e.isComposing || e.keyCode === 229 || e.repeat) return;
  if (e.key === 'Enter' && voice) {
    e.preventDefault();
    mic.click();
  } else if (e.key === 'Escape') {
    e.preventDefault();
    if (voice) {
      invoke('dictation_stop', { id: voice.id, cancel: true }).catch(console.error);
      endVoice(voice, true);
    } else if (!$('answer').parentElement.hidden) $('dismiss').click();
    else if (run) stop.click();
    else invoke('close');
  }
});
render();
field.focus();
