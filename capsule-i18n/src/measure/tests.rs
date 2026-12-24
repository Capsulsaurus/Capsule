use super::*;

fn shown(metres: f64, region: &str) -> (f64, LengthUnit) {
    let length = Length::of(metres, region);
    (length.value, length.unit)
}

#[test]
fn a_region_reads_its_own_units() {
    use LengthUnit::{Foot, Kilometre, Metre, Mile};
    for region in ["US", "en-US", "en_US.UTF-8", "es-US"] {
        assert_eq!(shown(4.8, region), (16.0, Foot), "{region}");
        assert_eq!(shown(3218.688, region), (2.0, Mile), "{region}");
    }
    // The region decides and not the language.
    for region in [
        "CA",
        "en-CA",
        "en_GB.UTF-8",
        "zh-Hans-CN",
        "C",
        "",
        "en",
        "POSIX",
    ] {
        assert_eq!(shown(4.8, region), (4.8, Metre), "{region}");
        assert_eq!(shown(3218.688, region), (3.2, Kilometre), "{region}");
    }
}

#[test]
fn a_value_is_rounded_for_reading() {
    use LengthUnit::{Foot, Kilometre, Metre};
    assert_eq!(shown(8848.86, "CA"), (8.8, Kilometre));
    assert_eq!(shown(42_195.0, "CA"), (42.0, Kilometre));
    assert_eq!(shown(-430.5, "CA"), (-431.0, Metre));
    assert_eq!(shown(-12.5, "US"), (-41.0, Foot));
    let zero = Length::of(-0.01, "CA");
    assert!(zero.value.is_sign_positive(), "never minus zero");
    assert_eq!(Length::of(9.96, "CA").decimals, 0);
}

/// Every locale words every unit.
#[test]
fn every_unit_has_a_message() {
    for unit in [
        LengthUnit::Metre,
        LengthUnit::Kilometre,
        LengthUnit::Foot,
        LengthUnit::Mile,
    ] {
        for locale in crate::supported_locales() {
            let message = crate::Bundle::for_locale(locale)
                .format(unit.key(), &[("value", crate::Value::Str("3"))]);
            assert!(message.contains('3'), "{locale} {}: {message}", unit.key());
            assert_ne!(message, unit.key());
        }
    }
}
