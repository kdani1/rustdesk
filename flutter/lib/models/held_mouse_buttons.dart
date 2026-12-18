/// The mouse buttons the peer believes are down because of this viewer's physical mouse.
///
/// A release can get lost on its way: two buttons let go together are reported as one combined
/// change that has no name in the protocol, and a release outside the remote image is dropped.
/// The peer then keeps the button pressed, and its desktop stops taking clicks anywhere but in
/// the active window. Comparing this with what the mouse reports finds such a release.
class HeldMouseButtons {
  int _held = 0;

  static List<int> split(int buttons) => [
        for (var bit = 1; bit <= buttons; bit <<= 1)
          if (buttons & bit != 0) bit
      ];

  void pressed(int buttons) => _held |= buttons;

  void released(int buttons) => _held &= ~buttons;

  /// Another path (relative mouse mode) owns the buttons now.
  void clear() => _held = 0;

  /// The buttons down on the peer that [physical] says are up, each to be released once.
  List<int> takeLost(int physical) {
    final lost = _held & ~physical;
    _held &= physical;
    return split(lost);
  }
}
