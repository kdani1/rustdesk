import 'package:flutter_hbb/models/held_mouse_buttons.dart';
import 'package:flutter_test/flutter_test.dart';

const left = 1, right = 2, middle = 4;

void main() {
  test('a normal click leaves nothing to release', () {
    final held = HeldMouseButtons()..pressed(right);
    expect(held.takeLost(right), isEmpty);
    held.released(right);
    expect(held.takeLost(0), isEmpty);
  });

  test('both buttons of a chord let go together are released', () {
    final held = HeldMouseButtons()
      ..pressed(left)
      ..pressed(right);
    expect(held.takeLost(0), [left, right]);
    expect(held.takeLost(0), isEmpty, reason: 'released once');
  });

  test('a drag keeps its button', () {
    final held = HeldMouseButtons()..pressed(left);
    expect(held.takeLost(left), isEmpty);
    expect(held.takeLost(left), isEmpty);
    expect(held.takeLost(0), [left]);
  });

  test('right swapped for left in one step releases right', () {
    final held = HeldMouseButtons()..pressed(right);
    expect(held.takeLost(left), [right]);
  });

  test('buttons owned by relative mode are left alone', () {
    final held = HeldMouseButtons()..pressed(right);
    held.clear();
    expect(held.takeLost(0), isEmpty);
  });

  test('a combined change splits into single buttons', () {
    expect(HeldMouseButtons.split(0), isEmpty);
    expect(HeldMouseButtons.split(left | right | middle | 16),
        [left, right, middle, 16]);
  });
}
