import { test } from 'node:test';
import assert from 'node:assert/strict';
import { composerEnterSubmits } from './composerEnter.ts';

function enter(modifiers = {}) {
  return {
    key: 'Enter',
    shiftKey: false,
    ctrlKey: false,
    metaKey: false,
    ...modifiers,
  };
}

test('desktop keeps the chat convention: Enter sends, Shift+Enter breaks the line', () => {
  assert.equal(composerEnterSubmits(enter(), false), true);
  assert.equal(composerEnterSubmits(enter({ shiftKey: true }), false), false);
});

test('touch devices invert it: return breaks the line, Ctrl+Enter still sends', () => {
  assert.equal(composerEnterSubmits(enter(), true), false);
  assert.equal(composerEnterSubmits(enter({ ctrlKey: true }), true), true);
  assert.equal(composerEnterSubmits(enter({ metaKey: true }), true), true);
  // Shift+Return stays a newline even where a keyboard can produce it.
  assert.equal(composerEnterSubmits(enter({ shiftKey: true }), true), false);
  assert.equal(composerEnterSubmits(enter({ shiftKey: true, ctrlKey: true }), true), false);
});

test('non-Enter keys never submit', () => {
  assert.equal(composerEnterSubmits({ ...enter(), key: 'a' }, false), false);
  assert.equal(composerEnterSubmits({ ...enter(), key: 'a' }, true), false);
});
