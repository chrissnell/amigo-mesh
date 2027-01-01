use amigo_core::command::number::{
    Cut7, Rounded3, atof, atoi, digits_only, looks_like_a_number, strtof,
};
use amigo_stock::{CliNumber, Functions, Version};
use proptest::prelude::*;

const TEXTS: &[&str] = &[
    "",
    "0",
    "-0",
    "1",
    "-1",
    "+1",
    "62.5",
    "62.5.0",
    "910.525",
    "869.618",
    "-122.3321",
    "  7",
    "\t7",
    "\n\x0b\x0c\r7",
    "\u{a0}7",
    "- 7",
    "--7",
    "+-7",
    ".",
    ".5",
    "5.",
    "-.5",
    "..5",
    "1e3",
    "1e+3",
    "1e-3",
    "1E3",
    "1e",
    "1e+",
    "1ee3",
    "1e3.5",
    "1e400",
    "1e-400",
    "-1e400",
    "3.4028235e38",
    "3.4028236e38",
    "1.17549435e-38",
    "1e-45",
    "16777217",
    "0.1",
    "0.30000001192092896",
    "0.50000002980232238769531250001",
    "nan",
    "NaN",
    "nano",
    "-nan",
    "inf",
    "INFINITY",
    "infinite",
    "-inf",
    "in",
    "0x10",
    "0X1f",
    "0x",
    "0xg",
    "0x.8",
    "0x1.8p3",
    "0x1.8p",
    "0x1p-3",
    "-0x1P+4",
    "0x1000001",
    "0x1000003",
    "0x100000100000000000000001",
    "0x8000008000000000000000000001",
    "0x1p99999999999",
    "0x0p9",
    "0x1.921fb54442d18p1",
    "0b1",
    "1,5",
    "1_000",
    "abc",
    "12abc",
    "2147483647",
    "-2147483648",
    "00012",
    "\u{663}",
];

fn same(a: f32, b: f64) -> bool {
    f64::from(a).to_bits() == b.to_bits() || a.is_nan() && b.is_nan()
}

fn check_text(stock: &Functions, text: &str) {
    let theirs = stock.parse_number(CliNumber::Strtof, text);
    assert!(
        same(strtof(text).unwrap_or(0.0), theirs),
        "strtof {text:?}: {theirs}"
    );
    let theirs = stock.parse_number(CliNumber::Atof, text);
    assert!(same(atof(text) as f32, theirs), "atof {text:?}: {theirs}");

    // On this computer, larger ones are cut in another way than on the chip.
    let digits = text.chars().filter(char::is_ascii_digit).count();
    if digits <= 9 {
        let theirs = stock.parse_number(CliNumber::Atoi, text);
        assert_eq!(f64::from(atoi(text)), theirs, "atoi {text:?}");
        let theirs = stock.parse_number(CliNumber::Digits, text);
        assert_eq!(f64::from(digits_only(text)), theirs, "digits {text:?}");
    }
}

fn check_value(stock: &Functions, value: f32) {
    assert_eq!(
        Cut7(value).to_string(),
        stock.format_number(value),
        "{value:?}"
    );
    if let Some(theirs) = stock.format_number_3(value) {
        assert_eq!(Rounded3(value).to_string(), theirs, "{value:?}");
    }
}

#[test]
fn number_formats() {
    let stock = Functions::open(Version::Current).unwrap();
    for text in TEXTS {
        check_text(&stock, text);
    }
    let edges = [
        0.0,
        -0.0,
        62.5,
        910.525,
        869.618,
        -122.3321,
        0.1,
        0.5,
        0.0005,
        0.000_499_99,
        0.001,
        0.9995,
        0.999_499,
        1.0005,
        -0.0005,
        -0.3,
        -1.5,
        99.9995,
        1e-7,
        1.2e-7,
        5.9e-8,
        1.1e-7,
        0.100_000_05,
        1.0,
        10.0,
        100.0,
        1000.0,
        8_388_607.5,
        8_388_608.0,
        16_777_216.0,
        2_147_483_500.0,
        2_147_483_600.0,
        -2_147_483_600.0,
        1e30,
        f32::MIN_POSITIVE,
        1e-45,
        f32::MAX,
        f32::INFINITY,
    ];
    for value in edges {
        for value in [value, -value, value.next_up(), value.next_down()] {
            check_value(&stock, value);
        }
    }
    // Every step of a setting with up to three decimals.
    for step in 0..=20_000_u16 {
        check_value(&stock, f32::from(step) / 1000.0);
    }
}

proptest! {
    #[test]
    fn any_number_is_read_and_written_like_stock(
        bits: u32,
        digits in "[-+ ]?[0-9]{0,12}\\.?[0-9]{0,12}([eE][-+]?[0-9]{0,2})?[.x0-9]{0,3}",
        hex in "-?0[xX][0-9a-fA-F]{0,18}\\.?[0-9a-fA-F]{0,8}(p[-+]?[0-9]{0,2})?",
        junk in "[-+.0-9xXeEpPinfNa ]{0,12}",
    ) {
        thread_local! {
            static STOCK: Functions = Functions::open(Version::Current).unwrap();
        }
        STOCK.with(|stock| {
            check_value(stock, f32::from_bits(bits));
            for text in [&digits, &hex, &junk] {
                check_text(stock, text);
            }
        });
    }
}

#[test]
fn numbers_that_are_too_large_become_the_largest() {
    assert_eq!(atoi("2147483648"), i32::MAX);
    assert_eq!(atoi("-99999999999999999999"), i32::MIN);
    assert_eq!(digits_only("4294967296"), u32::MAX);
    assert_eq!(digits_only("-5"), 0);
}

#[test]
fn words_are_no_numbers() {
    for text in ["nan", "-inf", "", " ", "x1", "-"] {
        assert!(!looks_like_a_number(text), "{text:?}");
    }
    for text in ["1", " -1", "+.5", ".", "\t2x"] {
        assert!(looks_like_a_number(text), "{text:?}");
    }
}
