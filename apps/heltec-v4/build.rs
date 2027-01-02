//! Gives the program the time at which it was built.

use std::env;
use std::time::{SystemTime, UNIX_EPOCH};

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn main() {
    for changed in [
        "Cargo.lock",
        "Cargo.toml",
        "build.rs",
        "src",
        "../../crates",
    ] {
        println!("cargo::rerun-if-changed={changed}");
    }
    println!("cargo::rerun-if-env-changed=SOURCE_DATE_EPOCH");
    // Builds that must be equal set this.
    let time: u64 = match env::var("SOURCE_DATE_EPOCH") {
        Ok(time) => time.parse().expect("SOURCE_DATE_EPOCH is not a number"),
        Err(_) => {
            let now = SystemTime::now().duration_since(UNIX_EPOCH);
            now.expect("the clock is before 1970").as_secs()
        }
    };
    println!("cargo::rustc-env=BUILD_TIME={time}");
    println!("cargo::rustc-env=BUILD_DATE={}", date(time / 86_400));
}

fn date(mut days: u64) -> String {
    let is_leap = |year: u64| {
        year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
    };
    let mut year = 1970;
    while days >= 365 + u64::from(is_leap(year)) {
        days -= 365 + u64::from(is_leap(year));
        year += 1;
    }
    let february = 28 + u64::from(is_leap(year));
    let lengths = [31, february, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let mut month = 0;
    while days >= lengths[month] {
        days -= lengths[month];
        month += 1;
    }
    format!("{} {} {year}", days + 1, MONTHS[month])
}
