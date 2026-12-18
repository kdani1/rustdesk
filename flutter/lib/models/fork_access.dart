import 'dart:convert';

class ForkAccessDevice {
  final String id;
  final bool trusted;

  /// The device's public key, empty when it runs a build without password sharing.
  final String box;
  final String code;

  ForkAccessDevice(this.id, this.trusted, this.box, this.code);
}

/// What src/fork_access.rs stores in the local option `fork-feed-access`.
class ForkAccess {
  final bool trusted;
  final bool canGrant;
  final String code;
  final List<ForkAccessDevice> devices;

  ForkAccess(this.trusted, this.canGrant, this.code, this.devices);

  static ForkAccess? parse(String raw) {
    if (raw.isEmpty) return null;
    try {
      final v = jsonDecode(raw);
      return ForkAccess(
        v['trusted'] == true,
        v['can_grant'] == true,
        v['code'] as String,
        [
          for (final d in v['devices'] as List)
            ForkAccessDevice(d['id'] as String, d['trusted'] == true,
                d['box'] as String, d['code'] as String)
        ],
      );
    } catch (_) {
      return null;
    }
  }

  ForkAccessDevice? _device(String id) {
    for (final d in devices) {
      if (d.id == id) return d;
    }
    return null;
  }

  /// The device this one may grant access to now, or null.
  ForkAccessDevice? grantable(String id) {
    final d = _device(id);
    return canGrant && d != null && !d.trusted && d.box.isNotEmpty ? d : null;
  }

  ForkAccessDevice? revocable(String id) {
    final d = _device(id);
    return canGrant && d != null && d.trusted ? d : null;
  }
}
