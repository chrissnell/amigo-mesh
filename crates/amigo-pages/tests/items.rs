//! Items in one page, whole and damaged.

mod common;

use amigo_flash_mock::{MockFlash, SECTOR_SIZE};
use amigo_pages::{Append, Error, HEADS_SIZE, ITEM_OVERHEAD, Page, Position, Step, item_size};
use common::*;
use embassy_futures::block_on;

fn blank() -> (MockFlash, Page<META>) {
    let mut flash = MockFlash::new(SECTOR_SIZE, 1);
    let page = block_on(Page::create(&mut flash, 0, FORMAT, &head(2, 0)));
    (flash, page.unwrap().unwrap())
}

fn append(flash: &mut MockFlash, page: &mut Page<META>, item: &[u8]) -> Position {
    match block_on(page.append(flash, item)) {
        Ok(Append::Stored(at)) => at,
        other => panic!("{other:?}"),
    }
}

fn load(flash: &mut MockFlash) -> Page<META> {
    block_on(Page::load(flash, 0, LONGEST as u16)).unwrap()
}

fn header(flash: &MockFlash, address: usize) -> [u8; ITEM_OVERHEAD] {
    flash.bytes()[address..][..ITEM_OVERHEAD]
        .try_into()
        .unwrap()
}

/// `sequential-storage` reads 8 bytes of data in the same way as the header of an item.
#[test]
fn short_items_are_not_taken_for_headers() {
    let (mut flash, mut page) = blank();
    append(&mut flash, &mut page, &[1; LONGEST]);
    let long = header(&flash, HEADS_SIZE);
    let mut too_long = long;
    too_long[4..6].copy_from_slice(&3000u16.to_le_bytes());

    let mut items = vec![vec![1; LONGEST]];
    for data in [[0xFF; 8], [0; 8], long, too_long] {
        for len in 0..=8 {
            items.push(data[..len].to_vec());
        }
    }
    let mut places = vec![Position::START];
    for item in &items[1..] {
        places.push(append(&mut flash, &mut page, item));
    }
    for mut page in [page, load(&mut flash)] {
        assert_eq!(visit(&mut flash, &mut page).unwrap(), items);
        let found = walk(&mut flash, &mut page).unwrap();
        assert!(found.iter().map(|(_, item)| item).eq(&items));
        assert!(found.iter().map(|(at, _)| at).eq(&places));
        // Nothing was taken for an item of a program with a larger buffer.
        assert_eq!(block_on(page.check_lengths(&mut flash, 0, FORMAT)), Ok(()),);
        // Every position can be used directly.
        for (at, item) in &found {
            let mut buffer = [0; LONGEST];
            flash.reset_stats();
            let again = block_on(page.next(&mut flash, *at, &mut buffer))
                .unwrap()
                .unwrap();
            assert_eq!((again.at, &buffer[..again.len]), (*at, &item[..]));
            assert!(flash.stats().reads <= 2);
        }
    }
}

#[test]
fn a_page_can_be_filled_to_the_last_byte() {
    for len in [0, 1, 8, 9, 100, LONGEST] {
        let (mut flash, mut page) = blank();
        let mut count = 0;
        while block_on(page.room_left(&mut flash)).unwrap() >= item_size(len) {
            append(&mut flash, &mut page, &vec![7; len]);
            count += 1;
        }
        assert_eq!(count, (SECTOR_SIZE - META) / item_size(len));
        assert_eq!(
            block_on(page.append(&mut flash, &vec![7; len])),
            Ok(Append::Failed),
        );
        assert_eq!(walk(&mut flash, &mut page).unwrap().len(), count);
        assert_eq!(visit(&mut flash, &mut page).unwrap().len(), count);
    }
}

#[test]
fn cleared_items_are_gone() {
    let (mut flash, mut page) = blank();
    for n in 0..20 {
        append(&mut flash, &mut page, &[n; 8]);
    }
    let see = |item: &[u8]| {
        if item[0].is_multiple_of(3) {
            Step::Clear
        } else {
            Step::Next
        }
    };
    let visited = block_on(page.visit(&mut flash, &mut [0; LONGEST], see)).unwrap();
    assert!(visited.not_cleared.is_none());
    let left: Vec<_> = (0..20).filter(|n| n % 3 != 0).map(|n| vec![n; 8]).collect();
    assert_eq!(visit(&mut flash, &mut page).unwrap(), left);
    assert_eq!(walk(&mut flash, &mut page).unwrap().len(), left.len());
}

#[test]
fn one_flipped_bit_loses_at_most_one_item() {
    for seed in 0..seeds(4) {
        let mut random = Random(seed);
        let (mut flash, mut page) = blank();
        let mut items = vec![];
        for n in 0..30u8 {
            let len = random.below(if n % 5 == 0 { 100 } else { 9 }) as usize;
            let mut item = vec![n];
            item.extend(random.bytes(len));
            append(&mut flash, &mut page, &item);
            items.push(item);
        }
        for bit in 0..u32::from(page.tail()) * 8 {
            let mut flash = flash.clone();
            flash.flip_bit(META as u32 + bit / 8, (bit % 8) as u8);
            let mut page = load(&mut flash);
            let found = visit(&mut flash, &mut page).unwrap();
            assert!(found.iter().all(|item| items.contains(item)));
            assert!(found.len() + 1 >= items.len(), "seed {seed}, bit {bit}");
            let walked = walk(&mut flash, &mut page).unwrap();
            assert!(walked.iter().map(|(_, item)| item).eq(&found));
        }
    }
}

/// `next` shows the library only the rest of a page. A length that points behind the end of the
/// page must not hide what follows.
#[test]
fn a_damaged_length_near_the_end_hides_nothing() {
    let (mut flash, mut page) = blank();
    append(&mut flash, &mut page, &[1; LONGEST]);
    let long = header(&flash, HEADS_SIZE);
    while block_on(page.append(&mut flash, &[2; 12])).unwrap() != Append::Failed {}
    let whole = walk(&mut flash, &mut page).unwrap();

    let last = SECTOR_SIZE - (SECTOR_SIZE - META - item_size(LONGEST)) % item_size(12);
    flash.overwrite((last - 4 * item_size(12)) as u32, &long);
    let mut page = load(&mut flash);
    let found = walk(&mut flash, &mut page).unwrap();
    assert_eq!(found.len(), whole.len() - 1);
    assert_eq!(visit(&mut flash, &mut page).unwrap().len(), found.len());
}

#[test]
fn lengths_are_checked() {
    let (mut flash, mut page) = blank();
    let too_long = block_on(page.append(&mut flash, &[0; LONGEST + 1]));
    assert_eq!(too_long, Err(Error::TooLong { max: LONGEST }));
    append(&mut flash, &mut page, &[5; LONGEST]);
    append(&mut flash, &mut page, &[6; 10]);

    let mut small = [0; LONGEST - 4];
    let needed = Error::BufferTooSmall { needed: LONGEST };
    let result = block_on(page.next(&mut flash, Position::START, &mut small));
    assert_eq!(result, Err(needed));

    // A program that now stores shorter items does not lose the longer one without a word.
    let mut page = block_on(Page::<META>::load(&mut flash, 0, 100)).unwrap();
    assert_eq!(visit(&mut flash, &mut page).unwrap(), [[6; 10]]);
    let result = block_on(page.check_lengths(&mut flash, 0, FORMAT));
    assert_eq!(result, Err(needed));
}

#[test]
fn heads_of_other_places_and_formats_are_not_accepted() {
    let (mut flash, _) = blank();
    let mut read =
        |index, format| block_on(Page::<META>::read_head(&mut flash, 0, index, format)).unwrap();
    assert_eq!(read(0, FORMAT), Some(head(2, 0)));
    assert_eq!(read(1, FORMAT), None);
    assert_eq!(read(0, FORMAT + 1), None);
    // One copy is enough.
    flash.flip_bit(4, 3);
    let found = block_on(Page::<META>::read_head(&mut flash, 0, 0, FORMAT));
    assert_eq!(found, Ok(Some(head(2, 0))));
}
