import 'dart:async';
import 'dart:convert';

import 'package:flutter/gestures.dart';
import 'package:flutter/widgets.dart';
import 'package:get/get.dart';

import '../common.dart';
import '../consts.dart';
import 'input_model.dart';
import 'platform_model.dart';

/// Meta Quest controller and pointer support for the mobile remote page.
///
/// The Android side (QuestInput.kt) forwards controller buttons and sticks as
/// "quest_input" method calls while a remote session is open on a Quest. They
/// are mapped here onto the existing mouse and key senders of [InputModel]:
///
///   right stick ........ move the remote cursor (frame-timed, ~60 Hz)
///   left stick ......... scroll wheel (vertical, or horizontal when pushed sideways);
///                        starts slowly and speeds up the longer it is held
///   triggers (L2/R2) ... left mouse button (held while held: drag works)
///   grips (L1/R1) ...... right mouse button
///   A .................. left mouse button      B ... right mouse button
///   X .................. Enter                  Y ... Esc
///   right stick press .. middle mouse button
///   left stick press ... toggle the input debug readout
///   D-pad / hat ........ arrow keys, D-pad centre = Enter
///
/// In "Quest pointer mode" (on by default on a Quest) the laser pointer and
/// direct touch are absolute: hover moves the remote cursor, press/release is a
/// left button press/release at that point, and moving while pressed drags.
/// See InputModel._questPointerEvent.

/// Verbose "[quest] ..." logging to the device log. Off by default (the events
/// are high-rate); flip to true and rebuild to debug. The on-screen debug
/// readout is separate and stays controllable at runtime (left-stick / menu).
const bool kQuestDebug = false;

class QuestInputModel {
  static const kOptionPointerMode = 'quest-pointer-mode';
  static const kOptionDebug = 'quest-input-debug';
  static const kOptionCursorOverlay = 'quest-cursor-overlay';
  static const kOptionAutoKeyboard = 'quest-auto-keyboard';
  static const kOptionKeyBar = 'quest-key-bar';
  static const kOptionMouseCapture = 'quest-mouse-capture';

  // Android KeyEvent key codes.
  static const _kDpadUp = 19;
  static const _kDpadDown = 20;
  static const _kDpadLeft = 21;
  static const _kDpadRight = 22;
  static const _kDpadCenter = 23;
  static const _kButtonA = 96;
  static const _kButtonB = 97;
  static const _kButtonX = 99;
  static const _kButtonY = 100;
  static const _kButtonL1 = 102;
  static const _kButtonR1 = 103;
  static const _kButtonL2 = 104;
  static const _kButtonR2 = 105;
  static const _kButtonThumbL = 106;
  static const _kButtonThumbR = 107;

  /// Cursor speed at full stick deflection, in logical screen pixels per second.
  static const double kCursorSpeed = 900;

  /// Thumbstick scrolling, in wheel notches per second at full deflection. It starts very
  /// slowly and speeds up only over several seconds of holding the stick in one direction
  /// (like shuttle seeking in a video): [kScrollStartNotchesPerSec] for the first
  /// [kScrollHoldSeconds], then a quadratic ramp that reaches [kScrollMaxNotchesPerSec]
  /// [kScrollRampSeconds] later. Less deflection scales it down further. One notch is about
  /// 100 px in a browser, so the start is about 50 px per second.
  static const double kScrollStartNotchesPerSec = 0.5;
  static const double kScrollMaxNotchesPerSec = 25;
  static const double kScrollHoldSeconds = 1.0;
  static const double kScrollRampSeconds = 8;

  /// Where on that curve a push starts. Tuned on the headset in two rounds: the wanted
  /// starting speed is what the curve gives 5.5 s in (about 8 notches/s), and it goes on
  /// accelerating from there as the curve does (25 notches/s after another 3.5 s).
  static const double kScrollRampLeadSeconds = 5.5;

  /// Wheel units per notch (WHEEL_DELTA), and the smallest smooth step sent in one message.
  static const int _kNotchUnits = 120;
  /// An eighth of a notch: small enough to look continuous in applications that scroll by
  /// the amount, few enough messages (4 a second at the start) for applications that
  /// scroll one step per wheel message whatever its amount.
  static const int _kScrollMinUnits = 15;

  // The Quest also turns a thumbstick push over a 2D panel into system scroll events
  // (Flutter PointerScrollEvents), many per second. They used to be sent on as one whole
  // wheel notch each, with no speed control at all. A stream of them now only says "the
  // stick is held in this direction" and drives the same ramp; a lone event (a real mouse
  // wheel click) is still one notch.
  /// A second event in the same direction within this window makes it a stream (held stick);
  /// a lone event is sent as one notch when the window ends.
  static const int _kSysScrollStreamGapUs = 250000;

  /// A stream ends when no event came for three times its last gap, within these bounds.
  static const int _kSysScrollIdleMinUs = 100000;
  static const int _kSysScrollIdleMaxUs = 400000;
  static const double _kStickDeadzone = 0.12;

  final InputModel input;
  QuestInputModel(this.input);

  final isQuest = false.obs;
  final pointerMode = true.obs;

  /// On-screen debug readout (the green status/event HUD). Off by default (it
  /// distracts in normal use); on only when the user enabled it, toggleable at
  /// runtime (left-stick click / Quest menu). Separate from the compile-time
  /// [kQuestDebug] logcat flag.
  final debug = false.obs;

  /// Draw the local software cursor in the remote view. Off by default (the
  /// Quest's own laser pointer is enough); toggleable from the Quest menu.
  final cursorOverlay = false.obs;

  /// Auto-open the soft keyboard when the remote cursor becomes a text caret
  /// (see CursorModel.remoteCursorIsText). On by default; toggleable.
  final autoKeyboard = true.obs;

  /// Row of extra keys below the remote image (Ctrl, Alt, Tab, Esc, arrows...): the Quest
  /// system keyboard has none of them. On by default; toggled from the toolbar.
  final keyBar = true.obs;

  /// Gamepad mode (QuestGamepadCapture.kt): Horizon OS routes the Touch controllers to this
  /// panel as a virtual gamepad, sent on to the host's virtual Xbox pad. True while the system
  /// holds the capture for us (Kotlin's on_state_changed "gamepad_capture"); the Meta button
  /// ends it.
  final gamepadCapture = false.obs;
  bool _gamepadWanted = false;
  Timer? _gamepadRefuseTimer;
  int _gamepadHost = -100;

  /// Physical mouse + a game on the host that hides and locks the pointer (QuestMouseCapture.kt):
  /// the Quest viewer follows the host's Misc.pointer_captured like the Windows viewer's automatic
  /// game mode. The host capturing turns Android pointer capture on (relative mouse straight from
  /// Kotlin to Rust), its release turns it off. Only with a Bluetooth / USB mouse connected;
  /// the laser and the controllers are unchanged. Option, on by default.
  final mouseAutoCapture = true.obs;

  /// A physical mouse is connected (Kotlin's quest_mouse "devices").
  final mousePresent = false.obs;
  String mouseNames = '';

  /// Android holds pointer capture for us (Kotlin's quest_mouse "capture").
  final mouseCaptured = false.obs;

  /// Set by the main remote page: display panels (DisplayActivity) never capture.
  bool mouseMainWindow = false;
  bool _hostCaptured = false;
  // Ctrl+Alt ended it: nothing until the host's next false -> true edge, as
  // relative_mouse_model.dart does for a manual exit.
  bool _mouseEscaped = false;
  bool _mouseGameMode = false;
  List<int>? _mouseRect; // remote view in window px: left, top, right, bottom
  bool? _mouseSentOn;
  String _mouseSentRect = '';
  bool _mouseRefusedShown = false;

  /// Called after a Quest pointer left click/drag is released (auto-keyboard hook), with the
  /// release position in local logical px.
  void Function(Offset localPos)? onLeftClick;
  /// Hover while no button is held (auto-keyboard disarm when the pointer leaves the click spot).
  void Function(Offset localPos)? onHover;

  /// The host's Misc.text_input_focus: what a click put the keyboard focus on (0 unknown,
  /// 1 not a text field, 2 editable text field). Newer Windows hosts only.
  void Function(int state)? onHostTextFocus;

  /// The host of this connection sent Misc.text_input_focus (handed on to display panels).
  bool hostAnswersFocus = false;
  final debugLines = <String>[].obs;
  final debugStatus = ''.obs;

  bool _attached = false;
  bool get attached => _attached;
  bool get pointerModeActive => isQuest.value && pointerMode.value;

  /// Sources that currently hold each mouse button; the button is down while the set is non-empty,
  /// so a laser click and a trigger press that arrive together send one press.
  final Map<MouseButtons, Set<String>> _held = {};

  double _lx = 0, _ly = 0, _rx = 0, _ry = 0;
  int _hatX = 0, _hatY = 0;
  bool _lt = false, _rt = false;
  Timer? _timer;
  int _lastTickUs = 0;
  double _scrollAccum = 0; // wheel units not sent yet
  double _scrollHeldSec = 0; // how long the stick has been held in _scrollDir
  int _scrollDir = 0; // +-1 vertical, +-2 horizontal, 0 = not scrolling
  int _sysScrollLastUs = 0; // time of the last system scroll event
  int _sysScrollDir = 0; // its direction, coded like _scrollDir
  bool _sysScrollStream = false; // the events come as a stream (held stick)
  int _sysScrollIdleUs = _kSysScrollIdleMaxUs; // silence that ends the current stream
  // The left-stick axes drove this scroll: the event stream must not take it over when the
  // stick drops back into its dead zone (it would continue at full speed).
  bool _stickOwnsScroll = false;
  Timer? _sysNotchTimer; // pending single notch for a lone event
  // One summary line per scroll in the device log, to tell what a stick push really does.
  int _dbgUnits = 0, _dbgMsgs = 0, _dbgSysEvents = 0;
  int _dbgSysGapMinUs = 0, _dbgSysGapMaxUs = 0;
  double _dbgStickMax = 0;
  bool _dbgFromStick = false;
  int _lastStatusUs = 0;
  int _lastPointerLogUs = 0;

  Future<void> attach() async {
    if (!isAndroid) return;
    _attached = true;
    pointerMode.value =
        bind.mainGetLocalOption(key: kOptionPointerMode) != 'N';
    debug.value = bind.mainGetLocalOption(key: kOptionDebug) == 'Y';
    cursorOverlay.value =
        bind.mainGetLocalOption(key: kOptionCursorOverlay) == 'Y';
    autoKeyboard.value =
        bind.mainGetLocalOption(key: kOptionAutoKeyboard) != 'N';
    keyBar.value = bind.mainGetLocalOption(key: kOptionKeyBar) != 'N';
    String model = '';
    try {
      final info = await platformFFI.invokeMethod('quest_get_info');
      if (info is Map) {
        isQuest.value = info['isQuest'] == true;
        model = '${info['manufacturer']} ${info['model']}';
      }
    } catch (e) {
      debugPrint('quest_get_info failed: $e');
    }
    if (!_attached || !isQuest.value) return;
    await _pushConfig();
    mouseAutoCapture.value =
        bind.mainGetLocalOption(key: kOptionMouseCapture) != 'N';
    if (mouseMainWindow) {
      // Kotlin answers with the mouse state it may have reported before this page existed.
      final r = await _mouseCall({'on': false, 'reason': 'page opened'});
      if (r is Map) mousePresent.value = r['present'] == true;
      _mouseSentOn = false;
      _updateMouseCapture('attach');
    }
    log('Quest input on ($model). Pointer mode ${pointerMode.value ? 'ON' : 'OFF'}. '
        'Left stick click hides this.');
  }

  /// Quest menu toggle. On: asks the system for the controllers for session [sid]; no grant
  /// within 1 s counts as refused (the system only grants it to the focused window).
  Future<void> setGamepadMode(bool on, String sid) async {
    _gamepadRefuseTimer?.cancel();
    _gamepadRefuseTimer = null;
    _gamepadWanted = on;
    if (!on) {
      await _gamepadCall({'on': false});
      return;
    }
    _gamepadHost = -100;
    final ok = await _gamepadCall({'on': true, 'sid': sid});
    if (!ok) {
      _gamepadWanted = false;
      showToast('Gamepad mód: ez a Quest rendszer nem támogatja');
      return;
    }
    if (gamepadCapture.value) return;
    _gamepadRefuseTimer = Timer(const Duration(seconds: 1), () {
      _gamepadRefuseTimer = null;
      if (!_gamepadWanted || gamepadCapture.value) return;
      _gamepadWanted = false;
      // Do not let a later focus change grab the controllers unasked.
      unawaited(_gamepadCall({'on': false}));
      showToast('Gamepad mód: a rendszer elutasította');
    });
  }

  /// Ends gamepad mode when the remote page closes. Kotlin's off = true is best effort here
  /// (the session is usually gone by then); the host unplugs on connection close anyway.
  void stopGamepadMode() {
    if (!_gamepadWanted && !gamepadCapture.value) return;
    _gamepadRefuseTimer?.cancel();
    _gamepadRefuseTimer = null;
    _gamepadWanted = false;
    gamepadCapture.value = false;
    unawaited(_gamepadCall({'on': false}));
  }

  Future<bool> _gamepadCall(Map<String, dynamic> args) async {
    try {
      return await platformFFI.invokeMethodWithResult<bool>(
              'quest_gamepad_capture', args) ==
          true;
    } catch (e) {
      debugPrint('quest_gamepad_capture failed: $e');
      return false;
    }
  }

  /// Kotlin: the system granted (true) or released (false, e.g. the Meta button) the capture.
  void onGamepadCapture(bool captured) {
    final was = gamepadCapture.value;
    gamepadCapture.value = captured;
    if (captured && !was) {
      _gamepadRefuseTimer?.cancel();
      _gamepadRefuseTimer = null;
      showToast('Gamepad mód: kilépés a Meta gombbal '
          '(vagy a két kar benyomva / Start+Select 1 mp-ig)');
    }
  }

  /// Kotlin: the host's Features.gamepad as the first sends saw it (1 = the pad gets it).
  void onGamepadHost(int value) {
    if (value == _gamepadHost) return;
    _gamepadHost = value;
    if (value == 0) {
      showToast('Gamepad mód: a gép nem fogad gamepadet');
    } else if (value == 2) {
      showToast('Gamepad mód: a gépen nincs ViGEmBus driver');
    }
  }

  Future<void> detach() async {
    if (!_attached) return;
    stopGamepadMode();
    _attached = false;
    _updateMouseCapture('page closed');
    _hostCaptured = false;
    _mouseEscaped = false;
    _mouseSentOn = null;
    mouseCaptured.value = false;
    _stopTimer();
    _resetSystemScroll();
    _lx = _ly = _rx = _ry = 0;
    _setHat(0, 0);
    _lt = _rt = false;
    _releaseAll();
    if (isQuest.value) {
      try {
        await platformFFI
            .invokeMethod('quest_input_config', {'active': false, 'debug': false});
      } catch (_) {}
    }
  }

  Future<void> _pushConfig() async {
    try {
      await platformFFI.invokeMethod('quest_input_config',
          {'active': _attached && isQuest.value, 'debug': debug.value});
    } catch (e) {
      debugPrint('quest_input_config failed: $e');
    }
  }

  void setPointerMode(bool v) {
    pointerMode.value = v;
    bind.mainSetLocalOption(key: kOptionPointerMode, value: v ? 'Y' : 'N');
    // Leaving pointer mode with the laser held must not leave the button stuck.
    _releaseSource('pointer');
    log('Pointer mode ${v ? 'ON' : 'OFF'}');
  }

  void setCursorOverlay(bool v) {
    cursorOverlay.value = v;
    bind.mainSetLocalOption(key: kOptionCursorOverlay, value: v ? 'Y' : 'N');
  }

  void setAutoKeyboard(bool v) {
    autoKeyboard.value = v;
    bind.mainSetLocalOption(key: kOptionAutoKeyboard, value: v ? 'Y' : 'N');
  }

  void setKeyBar(bool v) {
    keyBar.value = v;
    // The bar is the only place a locked modifier is shown and released.
    if (!v) input.resetModifiers();
    bind.mainSetLocalOption(key: kOptionKeyBar, value: v ? 'Y' : 'N');
  }

  void setDebug(bool v) {
    debug.value = v;
    bind.mainSetLocalOption(key: kOptionDebug, value: v ? 'Y' : 'N');
    if (!v) {
      debugLines.clear();
      debugStatus.value = '';
    }
    unawaited(_pushConfig());
  }

  // ------------------------------------------------------------ physical mouse capture

  /// The host's Misc.pointer_captured (InputModel.onHostPointerCaptured on Android).
  void onHostPointerCaptured(bool captured) {
    if (captured && !_hostCaptured) {
      _mouseEscaped = false;
      _mouseRefusedShown = false;
    }
    _hostCaptured = captured;
    debugPrint('[QuestMouse] host captured=$captured');
    _updateMouseCapture(captured ? 'host captured' : 'host released');
  }

  /// Connection error, restart or reconnect (InputModel.resetHostPointerCaptured): the host's
  /// state is unknown until it reports again, so a captured mouse is let go. The new connection's
  /// snapshot brings `true` back if the game still holds the pointer.
  void resetHostPointerCaptured(String why) {
    if (!_hostCaptured) return;
    _hostCaptured = false;
    debugPrint('[QuestMouse] host captured reset ($why)');
    _updateMouseCapture(why);
  }

  /// Keyboard permission or view-only changed (InputModel.questPermissionsChanged).
  void refreshMouseCapture(String why) => _updateMouseCapture(why);

  /// Quest menu toggle.
  void setMouseAutoCapture(bool v) {
    mouseAutoCapture.value = v;
    bind.mainSetLocalOption(key: kOptionMouseCapture, value: v ? 'Y' : 'N');
    if (v) _mouseEscaped = false;
    _updateMouseCapture(v ? 'option on' : 'option off');
  }

  /// Game mode (XrActivity) starts / ends: no capture in the immersive view.
  void setMouseGameMode(bool active) {
    _mouseGameMode = active;
    _updateMouseCapture(active ? 'game mode' : 'game mode ended');
  }

  /// The remote view's rectangle in logical px of this window; the re-entry click must land in it.
  void updateMouseRect(Rect logical, double devicePixelRatio) {
    final r = [
      (logical.left * devicePixelRatio).round(),
      (logical.top * devicePixelRatio).round(),
      (logical.right * devicePixelRatio).round(),
      (logical.bottom * devicePixelRatio).round(),
    ];
    final old = _mouseRect;
    if (old != null &&
        old[0] == r[0] &&
        old[1] == r[1] &&
        old[2] == r[2] &&
        old[3] == r[3]) {
      return;
    }
    _mouseRect = r;
    _updateMouseCapture('rect');
  }

  bool get _mouseWanted =>
      _attached &&
      mouseMainWindow &&
      isQuest.value &&
      mouseAutoCapture.value &&
      mousePresent.value &&
      _hostCaptured &&
      !_mouseEscaped &&
      !_mouseGameMode &&
      !input.isViewOnly &&
      !input.isViewCamera &&
      input.keyboardPerm &&
      input.isRelativeMouseModeSupported;

  void _updateMouseCapture(String why) {
    if (!isAndroid || !mouseMainWindow) return;
    bool on;
    try {
      on = _mouseWanted;
    } catch (_) {
      on = false; // the session's models are gone
    }
    final rect = _mouseRect?.join(',') ?? '';
    if (on == _mouseSentOn && (!on || rect == _mouseSentRect)) return;
    // Never tell Kotlin "off" before attach() asked it for the first time.
    if (!on && _mouseSentOn == null) return;
    final wasOn = _mouseSentOn == true;
    _mouseSentOn = on;
    _mouseSentRect = rect;
    if (on != wasOn) {
      bool flag(bool Function() f) {
        try {
          return f();
        } catch (_) {
          return false;
        }
      }

      debugPrint('[QuestMouse] capture wanted=$on ($why): attached=$_attached '
          'quest=${isQuest.value} option=${mouseAutoCapture.value} '
          'mouse=${mousePresent.value} host=$_hostCaptured escaped=$_mouseEscaped '
          'gameMode=$_mouseGameMode viewOnly=${flag(() => input.isViewOnly)} '
          'camera=${flag(() => input.isViewCamera)} kbd=${flag(() => input.keyboardPerm)} '
          'supported=${flag(() => input.isRelativeMouseModeSupported)} rect=$rect');
    }
    String? sid;
    try {
      sid = input.sessionId.toString();
    } catch (_) {}
    unawaited(_mouseCall({
      'on': on,
      if (sid != null) 'sid': sid,
      if (_mouseRect != null) 'rect': _mouseRect,
      'reason': why,
    }));
  }

  Future<dynamic> _mouseCall(Map<String, dynamic> args) async {
    try {
      return await platformFFI.invokeMethod('quest_mouse_capture', args);
    } catch (e) {
      debugPrint('[QuestMouse] quest_mouse_capture failed: $e');
      return null;
    }
  }

  /// Kotlin's "quest_mouse": {k: devices, present, names} / {k: capture, on, reason}.
  void onMousePlatformEvent(dynamic arguments) {
    if (arguments is! Map) return;
    switch (arguments['k']) {
      case 'devices':
        final present = arguments['present'] == true;
        mouseNames = arguments['names'] as String? ?? '';
        if (present != mousePresent.value) {
          debugPrint('[QuestMouse] mouse present=$present ($mouseNames)');
        }
        mousePresent.value = present;
        _updateMouseCapture(present ? 'mouse connected' : 'mouse removed');
        break;
      case 'capture':
        final on = arguments['on'] == true;
        final reason = arguments['reason'] as String? ?? '';
        final was = mouseCaptured.value;
        mouseCaptured.value = on;
        debugPrint('[QuestMouse] capture=$on ($reason)');
        if (on && !was) {
          // A laser / touch press in progress must not stay held on the host.
          input.questMouseCaptureStarted();
          _releaseSource('pointer');
          showToast('Egér befogva a játékhoz – kilépés: Meta gomb vagy Ctrl+Alt');
        } else if (!on && reason == 'escape') {
          _mouseEscaped = true;
          _updateMouseCapture('escape');
          showToast('Egér elengedve (Ctrl+Alt)');
        } else if (!on && reason == 'focus lost' && _hostCaptured) {
          showToast('Egér elengedve – kattints a képre a visszavételhez');
        } else if (!on && reason == 'refused' && !_mouseRefusedShown) {
          _mouseRefusedShown = true;
          showToast('Egér befogás: a rendszer nem engedélyezte');
        }
        break;
    }
  }

  void log(String line) {
    if (!debug.value) return;
    // While the readout is shown its lines go to logcat too, so a test can be read back.
    if (kQuestDebug || debug.value) debugPrint('[quest] $line');
    debugLines.add(line);
    if (debugLines.length > 7) debugLines.removeRange(0, debugLines.length - 7);
  }

  /// Flutter-side view of a pointer event, for the readout (what Flutter made of the event).
  void logPointer(PointerEvent e, String phase) {
    if (!debug.value) return;
    final nowUs = DateTime.now().microsecondsSinceEpoch;
    if ((phase == 'hover' || phase == 'move') && nowUs - _lastPointerLogUs < 150000) {
      return;
    }
    _lastPointerLogUs = nowUs;
    log('flutter $phase kind=${e.kind.name} btn=${e.buttons} '
        '(${e.localPosition.dx.toStringAsFixed(0)},${e.localPosition.dy.toStringAsFixed(0)})');
  }

  /// Entry point for the "quest_input" method call from Android.
  void onPlatformEvent(dynamic arguments) {
    if (arguments is! Map) return;
    final kind = arguments['k'];
    if (kind == 'dbg') {
      log('${arguments['t']}');
      return;
    }
    if (!_attached || !isQuest.value) return;
    if (kind == 'key') {
      _onKey((arguments['code'] as num).toInt(), arguments['down'] == true,
          (arguments['repeat'] as num?)?.toInt() ?? 0);
    } else if (kind == 'axes') {
      _onAxes(arguments);
    }
  }

  // ---- buttons ----

  int get heldButtonsMask {
    int m = 0;
    if (_held[MouseButtons.left]?.isNotEmpty ?? false) m |= kPrimaryMouseButton;
    if (_held[MouseButtons.right]?.isNotEmpty ?? false) m |= kSecondaryMouseButton;
    if (_held[MouseButtons.wheel]?.isNotEmpty ?? false) m |= kMiddleMouseButton;
    return m;
  }

  void button(MouseButtons b, String source, bool down) {
    final s = _held.putIfAbsent(b, () => <String>{});
    if (down) {
      if (s.add(source) && s.length == 1) {
        unawaited(input.sendMouse('down', b));
      }
    } else {
      if (s.remove(source) && s.isEmpty) {
        unawaited(input.sendMouse('up', b));
      }
    }
  }

  void _releaseSource(String source) {
    for (final b in _held.keys.toList()) {
      if (_held[b]!.contains(source)) button(b, source, false);
    }
  }

  void _releaseAll() {
    for (final e in _held.entries) {
      if (e.value.isNotEmpty) {
        e.value.clear();
        unawaited(input.sendMouse('up', e.key));
      }
    }
  }

  void _key(String name, bool down) {
    input.inputKey(name, down: down, press: false);
  }

  void _onKey(int code, bool down, int repeat) {
    if (repeat > 0) {
      // Auto-repeat: only the arrows repeat on the remote side; buttons stay held.
      final arrow = _arrowName(code);
      if (arrow != null && down) _key(arrow, true);
      return;
    }
    switch (code) {
      case _kButtonR2:
        button(MouseButtons.left, 'R2', down);
        break;
      case _kButtonL2:
        button(MouseButtons.left, 'L2', down);
        break;
      case _kButtonR1:
        button(MouseButtons.right, 'R1', down);
        break;
      case _kButtonL1:
        button(MouseButtons.right, 'L1', down);
        break;
      case _kButtonA:
        button(MouseButtons.left, 'A', down);
        break;
      case _kButtonB:
        button(MouseButtons.right, 'B', down);
        break;
      case _kButtonThumbR:
        button(MouseButtons.wheel, 'R3', down);
        break;
      case _kButtonX:
        _key('VK_ENTER', down);
        break;
      case _kButtonY:
        _key('VK_ESCAPE', down);
        break;
      case _kDpadCenter:
        _key('VK_ENTER', down);
        break;
      case _kButtonThumbL:
        if (down) {
          final v = !debug.value;
          if (v) {
            setDebug(true);
            log('Debug readout ON (left stick click to hide)');
          } else {
            setDebug(false);
          }
        }
        break;
      default:
        final arrow = _arrowName(code);
        if (arrow != null) _key(arrow, down);
    }
  }

  static String? _arrowName(int code) {
    switch (code) {
      case _kDpadUp:
        return 'VK_UP';
      case _kDpadDown:
        return 'VK_DOWN';
      case _kDpadLeft:
        return 'VK_LEFT';
      case _kDpadRight:
        return 'VK_RIGHT';
    }
    return null;
  }

  // ---- axes ----

  void _onAxes(Map a) {
    double d(String k) => (a[k] as num?)?.toDouble() ?? 0.0;
    _lx = d('lx');
    _ly = d('ly');
    _rx = d('rx');
    _ry = d('ry');
    _setHat(d('hx').round(), d('hy').round());
    // Analog triggers, with hysteresis so a half-pressed trigger does not chatter.
    final lt = d('lt'), rt = d('rt');
    if (!_lt && lt > 0.6) {
      _lt = true;
      button(MouseButtons.left, 'LT', true);
    } else if (_lt && lt < 0.35) {
      _lt = false;
      button(MouseButtons.left, 'LT', false);
    }
    if (!_rt && rt > 0.6) {
      _rt = true;
      button(MouseButtons.left, 'RT', true);
    } else if (_rt && rt < 0.35) {
      _rt = false;
      button(MouseButtons.left, 'RT', false);
    }
    if (debug.value) {
      final nowUs = DateTime.now().microsecondsSinceEpoch;
      if (nowUs - _lastStatusUs > 100000) {
        _lastStatusUs = nowUs;
        String f(double v) => v.toStringAsFixed(2);
        debugStatus.value =
            'L(${f(_lx)},${f(_ly)}) R(${f(_rx)},${f(_ry)}) hat($_hatX,$_hatY) '
            'trig(${f(lt)},${f(rt)}) buttons=$heldButtonsMask';
      }
    }
    if (_lx != 0 || _ly != 0 || _rx != 0 || _ry != 0) {
      _ensureTimer();
    }
  }

  void _setHat(int x, int y) {
    if (x != _hatX) {
      if (_hatX < 0) _key('VK_LEFT', false);
      if (_hatX > 0) _key('VK_RIGHT', false);
      if (x < 0) _key('VK_LEFT', true);
      if (x > 0) _key('VK_RIGHT', true);
      _hatX = x;
    }
    if (y != _hatY) {
      if (_hatY < 0) _key('VK_UP', false);
      if (_hatY > 0) _key('VK_DOWN', false);
      if (y < 0) _key('VK_UP', true);
      if (y > 0) _key('VK_DOWN', true);
      _hatY = y;
    }
  }

  static double _curve(double v) {
    final mag = ((v.abs() - _kStickDeadzone) / (1 - _kStickDeadzone)).clamp(0.0, 1.0);
    return (v < 0 ? -1 : 1) * mag * mag;
  }

  void _ensureTimer() {
    if (_timer != null) return;
    _lastTickUs = DateTime.now().microsecondsSinceEpoch;
    _timer = Timer.periodic(const Duration(milliseconds: 16), (_) => _tick());
  }

  void _stopTimer() {
    _timer?.cancel();
    _timer = null;
    _resetScroll();
  }

  /// The app is no longer in front (system menu, headset taken off): no stick event will
  /// arrive to say the stick was let go, so stop moving and scrolling now. Otherwise the
  /// last stick position would keep scrolling the host, faster and faster.
  void releaseSticks() {
    _lx = _ly = _rx = _ry = 0;
    _resetSystemScroll();
    _stopTimer();
  }

  void _resetSystemScroll() {
    _sysNotchTimer?.cancel();
    _sysNotchTimer = null;
    _sysScrollStream = false;
    _sysScrollDir = 0;
    _stickOwnsScroll = false;
  }

  /// A system scroll event (PointerScrollEvent) on a Quest. Returns true when it was taken
  /// over here, so the caller must not send it as a wheel notch itself.
  bool onSystemScroll(Offset delta) {
    if (!_attached || !isQuest.value) return false;
    final vertical = delta.dy.abs() >= delta.dx.abs();
    final v = vertical ? delta.dy : delta.dx;
    if (v == 0) return true;
    // Same sign convention as InputModel.onPointerSignalImage: down/right = negative wheel.
    final sign = v > 0 ? -1 : 1;
    final dir = (vertical ? 1 : 2) * sign;
    final nowUs = DateTime.now().microsecondsSinceEpoch;
    final gapUs = nowUs - _sysScrollLastUs;
    _sysScrollLastUs = nowUs;
    _dbgSysEvents++;
    if (_sysScrollStream && gapUs < _sysScrollIdleUs) {
      // The stream goes on; a new direction restarts the ramp in _tick.
      _sysScrollDir = dir;
      _noteStreamGap(gapUs);
      _ensureTimer();
      return true;
    }
    if (dir == _sysScrollDir && _sysNotchTimer != null) {
      // A second event before the first one's notch went out: a held stick, not a click.
      _sysNotchTimer?.cancel();
      _sysNotchTimer = null;
      _sysScrollStream = true;
      _noteStreamGap(gapUs);
      log('scroll: system event stream, gap ${gapUs ~/ 1000} ms');
      _ensureTimer();
      return true;
    }
    // First event after a pause. Wait to see whether more follow; if none does it was a
    // single wheel click and goes out as one notch.
    _sysScrollStream = false;
    _stickOwnsScroll = false;
    _sysScrollDir = dir;
    _sysNotchTimer?.cancel();
    _sysNotchTimer =
        Timer(const Duration(microseconds: _kSysScrollStreamGapUs), () {
      _sysNotchTimer = null;
      if (!_attached || _sysScrollStream) return;
      _sysScrollDir = 0;
      if (!input.keyboardPerm || input.isViewCamera) return;
      debugPrint('[quest] scroll: lone system event -> 1 notch');
      _wheel('wheel', vertical ? 0 : sign, vertical ? sign : 0);
    });
    return true;
  }

  void _noteStreamGap(int gapUs) {
    _sysScrollIdleUs =
        (3 * gapUs).clamp(_kSysScrollIdleMinUs, _kSysScrollIdleMaxUs);
    if (_dbgSysGapMinUs == 0 || gapUs < _dbgSysGapMinUs) _dbgSysGapMinUs = gapUs;
    if (gapUs > _dbgSysGapMaxUs) _dbgSysGapMaxUs = gapUs;
  }

  void _resetScroll() {
    if (_scrollDir != 0) {
      debugPrint('[quest] scroll end: ${_dbgFromStick ? 'stick axes' : 'system events'} '
          'dir=$_scrollDir held=${_scrollHeldSec.toStringAsFixed(2)}s '
          'sent=$_dbgUnits units in $_dbgMsgs msgs, stickMax=${_dbgStickMax.toStringAsFixed(2)}, '
          'sysEvents=$_dbgSysEvents gap=${_dbgSysGapMinUs ~/ 1000}..${_dbgSysGapMaxUs ~/ 1000} ms');
    }
    _dbgUnits = _dbgMsgs = _dbgSysEvents = 0;
    _dbgSysGapMinUs = _dbgSysGapMaxUs = 0;
    _dbgStickMax = 0;
    _scrollAccum = 0;
    _scrollHeldSec = 0;
    _scrollDir = 0;
  }

  void _tick() {
    final nowUs = DateTime.now().microsecondsSinceEpoch;
    if (_sysScrollStream && nowUs - _sysScrollLastUs >= _sysScrollIdleUs) {
      // The system scroll events stopped: the stick was let go.
      _sysScrollStream = false;
      _sysScrollDir = 0;
    }
    if (!_attached ||
        (_lx == 0 && _ly == 0 && _rx == 0 && _ry == 0 && !_sysScrollStream)) {
      _stopTimer();
      return;
    }
    final dt = ((nowUs - _lastTickUs) / 1e6).clamp(0.0, 0.05);
    _lastTickUs = nowUs;
    final ffi = input.parent.target;
    if (ffi == null || !input.keyboardPerm || input.isViewCamera) return;

    // Right stick: cursor. updatePan moves the local cursor, pans a zoomed canvas, sends the move.
    if (_rx != 0 || _ry != 0) {
      final dx = _curve(_rx) * kCursorSpeed * dt;
      final dy = _curve(_ry) * kCursorSpeed * dt;
      if (dx != 0 || dy != 0) {
        unawaited(ffi.cursorModel.updatePan(Offset(dx, dy), Offset.zero, false));
      }
    }

    // Left stick: wheel. Dominant axis only, so a slightly diagonal push does not scroll sideways.
    // Keep the axis already being scrolled unless the other one clearly dominates, so a
    // diagonal hold does not flip axes (and restart the ramp) on thumb tremor.
    final ax = _lx.abs(), ay = _ly.abs();
    final cur = _scrollDir.abs(); // 1 = vertical, 2 = horizontal, 0 = not scrolling
    final vertical = cur == 1
        ? ay * 1.5 >= ax
        : cur == 2
            ? ay > ax * 1.5
            : ay >= ax;
    final v = vertical ? _ly : _lx;
    final stick = _curve(v).abs(); // 0 inside the dead zone
    // The stick's own axes win (they carry how far it is pushed). A stream of system scroll
    // events counts as full deflection in its direction, but only for a scroll the axes
    // never drove.
    if (stick > 0) {
      _stickOwnsScroll = true;
    } else if (!_sysScrollStream) {
      _stickOwnsScroll = false;
    }
    final deflection =
        stick > 0 ? stick : (_sysScrollStream && !_stickOwnsScroll ? 1.0 : 0.0);
    // Smooth (partial notches) where the host takes high-resolution wheel input; a Linux
    // host turns every unit into a whole wheel click and an Android host swipes per
    // notch, so those get whole notches. Follows the "smooth scrolling" switch.
    final peer = input.peerPlatform;
    final smooth = input.dragScrollSmooth.value &&
        peer != kPeerPlatformLinux &&
        peer != kPeerPlatformAndroid;
    if (deflection > 0) {
      // Same sign convention as InputModel.onPointerSignalImage: stick down/right = scroll
      // down/right = negative wheel value.
      final int dir;
      if (stick > 0) {
        dir = (vertical ? 1 : 2) * (v > 0 ? -1 : 1);
      } else {
        dir = _sysScrollDir;
      }
      final sign = dir > 0 ? 1 : -1;
      final dirVertical = dir.abs() == 1;
      if (dir != _scrollDir) {
        // New direction or axis: start slowly again.
        _resetScroll();
        _scrollDir = dir;
        _dbgFromStick = stick > 0;
        // One small step at once, so a push answers immediately; the rest follows the ramp.
        if (smooth) _scrollAccum = _kScrollMinUnits.toDouble();
      }
      if (stick > _dbgStickMax) _dbgStickMax = stick;
      _scrollHeldSec += dt;
      final ramp = ((_scrollHeldSec +
                  kScrollRampLeadSeconds -
                  kScrollHoldSeconds) /
              kScrollRampSeconds)
          .clamp(0.0, 1.0);
      final notchesPerSec = kScrollStartNotchesPerSec +
          (kScrollMaxNotchesPerSec - kScrollStartNotchesPerSec) * ramp * ramp;
      _scrollAccum += deflection * notchesPerSec * dt * _kNotchUnits;
      if (smooth) {
        final units = _scrollAccum.truncate();
        if (units >= _kScrollMinUnits) {
          _scrollAccum -= units;
          _dbgUnits += units;
          _dbgMsgs++;
          final n = sign * units;
          _wheel('trackpad', dirVertical ? 0 : n, dirVertical ? n : 0);
        }
      } else {
        final notches = (_scrollAccum / _kNotchUnits).truncate();
        if (notches > 0) {
          _scrollAccum -= notches * _kNotchUnits;
          _dbgUnits += notches * _kNotchUnits;
          _dbgMsgs++;
          final n = sign * notches;
          _wheel('wheel', dirVertical ? 0 : n, dirVertical ? n : 0);
        }
      }
    } else {
      _resetScroll();
    }
  }

  /// [type] 'wheel' = whole notches, 'trackpad' = 1/120 notch units (see InputModel.dragScrollBy).
  void _wheel(String type, int x, int y) {
    unawaited(bind.sessionSendMouse(
        sessionId: input.sessionId,
        msg: json.encode(input.modify({'type': type, 'x': '$x', 'y': '$y'}))));
  }
}
