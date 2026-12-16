// Automatic game mode (Windows viewer): the rules RelativeMouseModel follows when the peer's
// pointer capture, the window or the user changes. Pure, so the rules can be unit-tested.

enum AutoMouseAction {
  none,
  // Enter relative mode now.
  enter,
  // Captured, but this window cannot take the mouse yet: retry.
  wait,
  // Released: leave relative mode once the release has held for the debounce.
  scheduleExit,
  exit,
}

/// [hostCaptured]: the peer's last Misc.pointer_captured. [autoOn]: the auto game mode option.
/// [enabled]: relative mode is on. [autoEntered]: auto mode started it (or adopted a manual
/// enable), so a release ends it. [suppressed]: the user left relative mode by hand while
/// captured. [windowActive]: this session's tab is selected in the focused window (or the
/// trigger is a pointer event on its image, which only the window under the cursor gets).
/// [releaseSettled]: the release has held for the debounce.
AutoMouseAction autoDecision({
  required bool hostCaptured,
  required bool autoOn,
  required bool enabled,
  required bool autoEntered,
  required bool suppressed,
  required bool windowActive,
  required bool releaseSettled,
}) {
  if (hostCaptured) {
    if (!autoOn || enabled || suppressed) return AutoMouseAction.none;
    return windowActive ? AutoMouseAction.enter : AutoMouseAction.wait;
  }
  if (enabled && autoEntered) {
    return releaseSettled ? AutoMouseAction.exit : AutoMouseAction.scheduleExit;
  }
  return AutoMouseAction.none;
}

/// A manual enable while the peer holds the pointer counts as automatic, so the release frees
/// the mouse.
bool autoAdoptsManualEnable({required bool hostCaptured, required bool autoOn}) =>
    hostCaptured && autoOn;

/// A manual exit while the peer holds the pointer, in the window the user is in, keeps auto
/// mode from taking the mouse back until the next click.
bool autoSuppressesAfterManualExit(
        {required bool hostCaptured,
        required bool autoOn,
        required bool windowActive}) =>
    hostCaptured && autoOn && windowActive;
