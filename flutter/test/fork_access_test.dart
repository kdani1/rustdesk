import 'dart:convert';

import 'package:flutter_hbb/models/fork_access.dart';
import 'package:flutter_test/flutter_test.dart';

String _raw({bool canGrant = true}) => jsonEncode({
      'trusted': true,
      'can_grant': canGrant,
      'code': 'AAAA',
      'devices': [
        {'id': '1', 'trusted': false, 'box': 'k1', 'code': 'C1'},
        {'id': '2', 'trusted': true, 'box': 'k2', 'code': 'C2'},
        {'id': '3', 'trusted': false, 'box': '', 'code': ''},
      ]
    });

void main() {
  test('only an untrusted device with a key can be granted', () {
    final a = ForkAccess.parse(_raw())!;
    expect(a.grantable('1')?.code, 'C1');
    expect(a.grantable('2'), isNull);
    expect(a.grantable('3'), isNull);
    expect(a.grantable('9'), isNull);
    expect(a.revocable('2')?.id, '2');
    expect(a.revocable('1'), isNull);
  });

  test('nothing can be changed away from the home network', () {
    final a = ForkAccess.parse(_raw(canGrant: false))!;
    expect(a.grantable('1'), isNull);
    expect(a.revocable('2'), isNull);
  });

  test('missing or broken data gives no access info', () {
    expect(ForkAccess.parse(''), isNull);
    expect(ForkAccess.parse('{'), isNull);
    expect(ForkAccess.parse('{"trusted":true}'), isNull);
  });
}
