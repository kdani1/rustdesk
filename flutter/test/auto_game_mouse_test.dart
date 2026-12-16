import 'package:flutter_hbb/models/auto_game_mouse.dart';
import 'package:flutter_test/flutter_test.dart';

AutoMouseAction decide({
  bool hostCaptured = true,
  bool autoOn = true,
  bool enabled = false,
  bool autoEntered = false,
  bool suppressed = false,
  bool windowActive = true,
  bool releaseSettled = false,
}) =>
    autoDecision(
      hostCaptured: hostCaptured,
      autoOn: autoOn,
      enabled: enabled,
      autoEntered: autoEntered,
      suppressed: suppressed,
      windowActive: windowActive,
      releaseSettled: releaseSettled,
    );

void main() {
  test('a capture enters, or waits for the window', () {
    expect(decide(), AutoMouseAction.enter);
    expect(decide(windowActive: false), AutoMouseAction.wait);
    expect(decide(autoOn: false), AutoMouseAction.none);
  });

  test('a release under the debounce keeps relative mode', () {
    // Released: the exit waits for the debounce.
    expect(decide(hostCaptured: false, enabled: true, autoEntered: true),
        AutoMouseAction.scheduleExit);
    // Captured again before it fired: when it fires, nothing happens.
    expect(
        decide(enabled: true, autoEntered: true, releaseSettled: true),
        AutoMouseAction.none);
  });

  test('a release that holds exits', () {
    expect(
        decide(
            hostCaptured: false,
            enabled: true,
            autoEntered: true,
            releaseSettled: true),
        AutoMouseAction.exit);
  });

  test('a manual enable while captured is adopted', () {
    expect(autoAdoptsManualEnable(hostCaptured: true, autoOn: true), isTrue);
    expect(autoAdoptsManualEnable(hostCaptured: false, autoOn: true), isFalse);
    final adopted = autoAdoptsManualEnable(hostCaptured: true, autoOn: true);
    expect(
        decide(
            hostCaptured: false,
            enabled: true,
            autoEntered: adopted,
            releaseSettled: true),
        AutoMouseAction.exit);
    // A manual enable without a capture stays when the peer captures and releases.
    expect(
        decide(
            hostCaptured: false,
            enabled: true,
            autoEntered: false,
            releaseSettled: true),
        AutoMouseAction.none);
  });

  test('a manual exit suppresses re-entry until a click', () {
    final suppressed = autoSuppressesAfterManualExit(
        hostCaptured: true, autoOn: true, windowActive: true);
    expect(suppressed, isTrue);
    expect(decide(suppressed: suppressed), AutoMouseAction.none);
    // The click clears it.
    expect(decide(suppressed: false), AutoMouseAction.enter);
    // A tab switch away is not a manual exit.
    expect(
        autoSuppressesAfterManualExit(
            hostCaptured: true, autoOn: true, windowActive: false),
        isFalse);
  });
}
