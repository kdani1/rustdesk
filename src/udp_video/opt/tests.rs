//! Harness seam tests: the override map and the `k=v` lists. Each test uses keys of its own, so
//! they do not disturb each other or the product's options; nothing here calls `set_option`.

use super::*;

#[test]
fn latency_harness_opt_no_override_reads_config() {
    let key = "harness-test-opt-none";
    assert_eq!(get(key), Config::get_option(key));
    assert_eq!(get_local(key), LocalConfig::get_option(key));
}

#[test]
fn latency_harness_opt_override_precedence_and_clear() {
    let key = "harness-test-opt-precedence";
    let config = Config::get_option(key);
    let local = LocalConfig::get_option(key);
    set_override(key, "host-value");
    assert!(active());
    assert_eq!(get(key), "host-value");
    // A host override is not a viewer one.
    assert_eq!(get_local(key), local);
    set_local_override(key, "viewer-value");
    assert_eq!(get_local(key), "viewer-value");
    assert_eq!(get(key), "host-value");
    // The newer value wins; an empty override is a value too.
    set_override(key, "");
    assert_eq!(get(key), "");
    clear_override(key);
    assert_eq!(get(key), config);
    assert_eq!(get_local(key), "viewer-value");
    clear_local_override(key);
    assert_eq!(get_local(key), local);
    // Another key is never affected.
    set_override(key, "x");
    assert_eq!(get("harness-test-opt-other"), Config::get_option("harness-test-opt-other"));
    clear_override(key);
    assert_eq!(get(key), config);
}

#[test]
fn latency_harness_opt_run_tag_field() {
    // The product's own value when nothing is overridden.
    let own = Config::get_option(OPTION_LATENCY_RUN_TAG);
    if own.trim().is_empty() {
        assert_eq!(run_tag_field(), "");
    }
    set_override(OPTION_LATENCY_RUN_TAG, " ab 12=c ");
    assert_eq!(run_tag_field(), " run=ab_12_c");
    set_override(OPTION_LATENCY_RUN_TAG, "");
    assert_eq!(run_tag_field(), "");
    clear_override(OPTION_LATENCY_RUN_TAG);
}

#[test]
fn latency_harness_opt_parse_kv() {
    assert!(parse_kv("").is_empty());
    assert!(parse_kv(" ; ;, ").is_empty());
    assert_eq!(
        parse_kv(" a=1; B = x ,c=;d"),
        vec![
            Ok(("a".to_owned(), "1".to_owned())),
            Ok(("b".to_owned(), "x".to_owned())),
            Ok(("c".to_owned(), "".to_owned())),
            Err("d".to_owned()),
        ]
    );
    assert_eq!(parse_kv("=5"), vec![Err("=5".to_owned())]);
    // Only the first '=' splits.
    assert_eq!(
        parse_kv("k=a=b"),
        vec![Ok(("k".to_owned(), "a=b".to_owned()))]
    );
}

#[derive(Default, Debug, PartialEq)]
struct T {
    x: f64,
    n: u32,
    b: bool,
}

fn set_t(t: &mut T, k: &str, v: &str) -> Result<(), KvError> {
    match k {
        "x" => t.x = kv_f64(v)?,
        "n" => t.n = kv_int(v)?,
        "b" => t.b = kv_bool(v)?,
        _ => return Err(KvError::Unknown),
    }
    Ok(())
}

#[test]
fn latency_harness_opt_apply_kv() {
    let mut t = T::default();
    let bad = apply_kv("harness-test-kv", "x=1.5;n=7;b=Y", &mut t, set_t);
    assert!(bad.is_empty(), "{bad:?}");
    assert_eq!(t, T { x: 1.5, n: 7, b: true });
    // Unknown keys and bad values are ignored; the rest still applies.
    let mut t = T::default();
    let bad = apply_kv(
        "harness-test-kv",
        "zz=1;x=-1;n=abc;b=maybe;x=nan;n=3;junk",
        &mut t,
        set_t,
    );
    assert_eq!(t, T { x: 0.0, n: 3, b: false });
    assert_eq!(
        bad,
        vec![
            "zz: unknown".to_owned(),
            "x=-1: bad value".to_owned(),
            "n=abc: bad value".to_owned(),
            "b=maybe: bad value".to_owned(),
            "x=nan: bad value".to_owned(),
            "junk: no =".to_owned(),
        ]
    );
    // Empty: nothing changes, nothing to log.
    let mut t = T::default();
    assert!(apply_kv("harness-test-kv", "", &mut t, set_t).is_empty());
    assert_eq!(t, T::default());
}

#[test]
fn latency_harness_opt_kv_values() {
    assert_eq!(kv_f64("0"), Ok(0.0));
    assert_eq!(kv_f64("2.5"), Ok(2.5));
    assert_eq!(kv_f64("inf"), Err(KvError::Bad));
    assert_eq!(kv_f64("-0.1"), Err(KvError::Bad));
    assert_eq!(kv_int::<u8>("255"), Ok(255));
    assert_eq!(kv_int::<u8>("256"), Err(KvError::Bad));
    assert_eq!(kv_int::<u64>("-1"), Err(KvError::Bad));
    for v in ["1", "Y", "yes", "TRUE", "on"] {
        assert_eq!(kv_bool(v), Ok(true), "{v}");
    }
    for v in ["0", "n", "No", "false", "OFF"] {
        assert_eq!(kv_bool(v), Ok(false), "{v}");
    }
    assert_eq!(kv_bool(""), Err(KvError::Bad));
}
