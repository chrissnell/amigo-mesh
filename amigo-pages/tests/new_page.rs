//! A page that is filled first and taken into use afterwards.

mod common;

use amigo_flash_mock::{Cut, Fault, MockError, MockFlash, Operation, SECTOR_SIZE};
use amigo_pages::{Append, Error, HEADS_SIZE, Head, NewPage, Page};
use common::*;
use embassy_futures::block_on;
use embedded_storage_async::nor_flash::{ErrorType, NorFlash, ReadNorFlash};

const ITEMS: u8 = 5;

fn prepare(flash: &mut MockFlash) -> Result<Option<NewPage<META>>> {
    block_on(Page::prepare(flash, 0, FORMAT, &head(7, 0)))
}

fn fill(flash: &mut MockFlash) -> Result<Option<Page<META>>> {
    let mut new = prepare(flash)?.ok_or(Error::NotWritten)?;
    for n in 0..ITEMS {
        let stored = block_on(new.append(flash, &[n; 30]))?;
        assert_ne!(stored, Append::Failed);
    }
    block_on(new.take_into_use(flash))
}

fn read_head(flash: &mut MockFlash) -> Option<Head> {
    block_on(Page::<META>::read_head(flash, 0, 0, FORMAT)).unwrap()
}

fn items(flash: &mut MockFlash) -> Vec<Vec<u8>> {
    let mut page = block_on(Page::load(flash, 0, LONGEST as u16)).unwrap();
    let found = visit(flash, &mut page).unwrap();
    let walked = walk(flash, &mut page).unwrap();
    assert!(walked.iter().map(|(_, item)| item).eq(&found));
    found
}

fn expected() -> Vec<Vec<u8>> {
    (0..ITEMS).map(|n| vec![n; 30]).collect()
}

/// Full of items, and with the head of an older page.
fn old_page() -> MockFlash {
    let mut flash = MockFlash::new(SECTOR_SIZE, 1);
    let page = block_on(Page::<META>::create(&mut flash, 0, FORMAT, &head(3, 0)));
    let mut page = page.unwrap().unwrap();
    while block_on(page.append(&mut flash, &[0xAB; 30])).unwrap() != Append::Failed {}
    flash
}

/// The order of writing is new, the result is not.
#[test]
fn the_bytes_are_the_same_as_with_create() {
    let mut first = old_page();
    fill(&mut first).unwrap().unwrap();
    let mut other = old_page();
    let page = block_on(Page::<META>::create(&mut other, 0, FORMAT, &head(7, 0)));
    let mut page = page.unwrap().unwrap();
    for n in 0..ITEMS {
        let stored = block_on(page.append(&mut other, &[n; 30]));
        assert_ne!(stored, Ok(Append::Failed));
    }
    assert!(first.bytes() == other.bytes());
}

/// With the new head, the page has everything. Without it, it can be filled again.
#[test]
fn cut_at_every_step() {
    let start = old_page();
    let mut done = start.clone();
    done.reset_stats();
    fill(&mut done).unwrap().unwrap();
    let steps = done.stats().steps;
    let heads = (HEADS_SIZE / 4) as u64;
    let mut one_copy = 0;

    for step in 0..steps {
        for seed in 0..seeds(if step == 0 { 400 } else { 20 }) {
            let mut flash = start.clone();
            flash.reseed(seed ^ step << 32);
            flash.cut_power_at(Cut::Step(step));
            let error = fill(&mut flash).unwrap_err();
            assert_eq!(error, Error::Flash(MockError::PowerLost));
            let mut again = flash.clone();
            flash.power_on();
            match read_head(&mut flash) {
                Some(found) if found.generation == 7 => {
                    assert!(step >= steps - heads);
                    assert_eq!(items(&mut flash), expected());
                    one_copy += 1;
                }
                // The old head, if the erase was interrupted before it got there.
                Some(found) => assert_eq!((found, step), (head(3, 0), 0)),
                None => {}
            }

            // Cut once more while it is filled again, then left to finish.
            again.power_on();
            again.cut_power_at(Cut::Step(seed % steps));
            fill(&mut again).unwrap_err();
            again.power_on();
            fill(&mut again).unwrap().unwrap();
            assert!(again.bytes() == done.bytes());
            assert_eq!(again.stats().impossible_words, 0);
        }
    }
    assert!(one_copy > 0);
}

/// An erase that reports success, but leaves something. Old items behind the new ones would
/// count as soon as the page has a head.
#[test]
fn a_page_that_is_not_blank_is_not_filled() {
    let old = old_page();
    for left in (0..SECTOR_SIZE).step_by(4) {
        let mut flash = WeakErase {
            flash: old.clone(),
            left,
        };
        let new = block_on(Page::<META>::prepare(&mut flash, 0, FORMAT, &head(7, 0)));
        let blank = old.bytes()[left..][..4] == [0xFF; 4];
        assert_eq!(new.unwrap().is_some(), blank, "at {left}");
    }
}

#[test]
fn nothing_is_taken_into_use_after_an_error() {
    for operation in [Operation::Write, Operation::Read] {
        let mut flash = old_page();
        let mut new = prepare(&mut flash).unwrap().unwrap();
        assert_ne!(
            block_on(new.append(&mut flash, &[1; 30])),
            Ok(Append::Failed)
        );
        flash.inject(Fault {
            operation,
            range: 0..SECTOR_SIZE as u32,
            times: Some(1),
        });
        let error = Err(Error::Flash(MockError::Injected(operation)));
        assert_eq!(block_on(new.append(&mut flash, &[2; 30])), error);
        // Another item that is stored does not make up for it.
        assert_ne!(
            block_on(new.append(&mut flash, &[3; 30])),
            Ok(Append::Failed)
        );
        let result = block_on(new.take_into_use(&mut flash));
        assert_eq!(result.unwrap_err(), Error::Incomplete);
        assert_eq!(read_head(&mut flash), None);

        fill(&mut flash).unwrap().unwrap();
        assert_eq!(items(&mut flash), expected());
    }

    // An item that is too long is missing too.
    let mut flash = old_page();
    let mut new = prepare(&mut flash).unwrap().unwrap();
    let too_long = Err(Error::TooLong { max: LONGEST });
    assert_eq!(
        block_on(new.append(&mut flash, &[0; LONGEST + 1])),
        too_long
    );
    let result = block_on(new.take_into_use(&mut flash));
    assert_eq!(result.unwrap_err(), Error::Incomplete);
}

/// A spot that does not take an item is skipped by the next try, as in a page in use.
#[test]
fn a_bad_spot_can_be_passed() {
    let mut flash = old_page();
    let mut new = prepare(&mut flash).unwrap().unwrap();
    flash.overwrite(META as u32 + 12, &[0; 4]);
    let mut tries = 1;
    while block_on(new.append(&mut flash, &[1; 30])).unwrap() == Append::Failed {
        tries += 1;
    }
    assert!(tries > 1);
    block_on(new.take_into_use(&mut flash)).unwrap().unwrap();
    assert_eq!(read_head(&mut flash), Some(head(7, 0)));
    assert_eq!(items(&mut flash), [[1; 30]]);
}

#[test]
fn a_head_that_is_not_kept_is_reported() {
    for copy in 0..2 {
        let mut flash = old_page();
        let new = prepare(&mut flash).unwrap().unwrap();
        flash.overwrite(copy * Head::SIZE as u32, &[0; 4]);
        let page = block_on(new.take_into_use(&mut flash)).unwrap();
        assert!(page.is_none());
        // One copy is enough for the next start.
        assert_eq!(read_head(&mut flash).is_some(), copy == 1);
    }
}

/// Flash whose erase leaves one word as it was.
struct WeakErase {
    flash: MockFlash,
    left: usize,
}

impl ErrorType for WeakErase {
    type Error = MockError;
}

impl ReadNorFlash for WeakErase {
    const READ_SIZE: usize = MockFlash::READ_SIZE;

    async fn read(&mut self, at: u32, bytes: &mut [u8]) -> core::result::Result<(), MockError> {
        self.flash.read(at, bytes).await
    }

    fn capacity(&self) -> usize {
        self.flash.capacity()
    }
}

impl NorFlash for WeakErase {
    const WRITE_SIZE: usize = MockFlash::WRITE_SIZE;
    const ERASE_SIZE: usize = MockFlash::ERASE_SIZE;

    async fn erase(&mut self, from: u32, to: u32) -> core::result::Result<(), MockError> {
        let old = self.flash.bytes()[self.left..][..4].to_vec();
        self.flash.erase(from, to).await?;
        self.flash.overwrite(self.left as u32, &old);
        Ok(())
    }

    async fn write(&mut self, at: u32, bytes: &[u8]) -> core::result::Result<(), MockError> {
        self.flash.write(at, bytes).await
    }
}
