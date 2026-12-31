//! A small store of values by key, as an example of the rules in the documentation of the crate,
//! with the power cut at every step.

mod common;

use std::collections::BTreeMap;

use amigo_flash_mock::{Cut, MockError, MockFlash, Operation, SECTOR_SIZE};
use amigo_pages::{Append, Error, Head, Page, Position, in_turn, newest, oldest_first};
use common::*;
use embassy_futures::block_on;

const KEYS: usize = 16;

/// The last item of a key counts. An item without a value means that the key was removed.
struct Map<'a> {
    flash: &'a mut MockFlash,
    /// Generation, 0 for a free page.
    pages: Vec<(u32, Page<META>)>,
    index: [Option<(usize, Position)>; KEYS],
    buffer: [u8; LONGEST],
}

impl<'a> Map<'a> {
    async fn open(flash: &'a mut MockFlash) -> Result<Self> {
        let count = flash.bytes().len() / SECTOR_SIZE;
        let free = (0, Page::restore(0, 0, LONGEST as u16));
        let mut map = Self {
            flash,
            pages: vec![free; count],
            index: [None; KEYS],
            buffer: [0; LONGEST],
        };
        for (index, page) in map.pages.iter_mut().enumerate() {
            let start = (index * SECTOR_SIZE) as u32;
            let flash = &mut *map.flash;
            if let Some(head) = Page::<META>::read_head(flash, start, index as u16, FORMAT).await? {
                *page = (
                    head.generation,
                    Page::load(flash, start, LONGEST as u16).await?,
                );
            }
        }
        for index in map.order() {
            let mut from = Position::START;
            let page = &mut map.pages[index].1;
            while let Some(found) = page.next(map.flash, from, &mut map.buffer).await? {
                map.index[usize::from(map.buffer[0])] = Some((index, found.at));
                from = found.after;
            }
        }
        Ok(map)
    }

    fn order(&self) -> Vec<usize> {
        oldest_first(self.pages.len(), |index| self.pages[index].0).collect()
    }

    fn current(&self) -> Option<usize> {
        newest(self.pages.iter().map(|page| page.0))
    }

    async fn get(&mut self, key: u8) -> Result<Option<Vec<u8>>> {
        let Some((index, at)) = self.index[usize::from(key)] else {
            return Ok(None);
        };
        let page = &mut self.pages[index].1;
        let found = page.next(self.flash, at, &mut self.buffer).await?;
        let found = found.expect("it was there");
        assert_eq!((found.at, self.buffer[0]), (at, key));
        let value = &self.buffer[1..found.len];
        Ok((!value.is_empty()).then(|| value.to_vec()))
    }

    async fn set(&mut self, key: u8, value: &[u8]) -> Result<()> {
        let item = [&[key], value].concat();
        for _ in 0..3 {
            if let Some(current) = self.current()
                && self.append(current, &item).await?
            {
                return Ok(());
            }
            self.open_page().await?;
        }
        Err(Error::NotWritten)
    }

    async fn append(&mut self, to: usize, item: &[u8]) -> Result<bool> {
        let page = &mut self.pages[to].1;
        let Append::Stored(at) = page.append(self.flash, item).await? else {
            return Ok(false);
        };
        self.index[usize::from(item[0])] = Some((to, at));
        Ok(true)
    }

    /// Fills a page and takes it into use. If that is the last one, the last items of the oldest
    /// go with it, so that the oldest can be erased next time.
    async fn open_page(&mut self) -> Result<()> {
        let order = self.order();
        let free =
            in_turn(self.current(), self.pages.len()).find(|index| self.pages[*index].0 == 0);
        let index = free.unwrap_or_else(|| order[0]);
        assert!(self.index.iter().flatten().all(|(page, _)| *page != index));
        let generation = self.current().map_or(1, |current| self.pages[current].0) + 1;
        self.pages[index].0 = 0;

        let head = Head {
            generation,
            ..head(0, index as u16)
        };
        let start = (index * SECTOR_SIZE) as u32;
        let new = Page::prepare(self.flash, start, FORMAT, &head).await?;
        let mut new = new.ok_or(Error::NotWritten)?;

        let mut moved = vec![];
        let others = order.iter().filter(|other| **other != index);
        if others.clone().count() + 1 == self.pages.len() {
            let oldest = *others.clone().next().unwrap();
            let mut from = Position::START;
            let page = &mut self.pages[oldest].1;
            while let Some(found) = page.next(self.flash, from, &mut self.buffer).await? {
                from = found.after;
                let key = usize::from(self.buffer[0]);
                if self.index[key] == Some((oldest, found.at)) {
                    let item = &self.buffer[..found.len];
                    let Append::Stored(at) = new.append(self.flash, item).await? else {
                        panic!("too much for one page");
                    };
                    moved.push((key, at));
                }
            }
        }
        let page = new.take_into_use(self.flash).await?;
        self.pages[index] = (generation, page.ok_or(Error::NotWritten)?);
        for (key, at) in moved {
            self.index[key] = Some((index, at));
        }
        Ok(())
    }
}

type Model = BTreeMap<u8, Vec<u8>>;

/// Values of 0 to 9 bytes are as common as long ones. An empty one removes the key.
fn change(random: &mut Random) -> (u8, Vec<u8>) {
    let len = [1, 10, 10, 100, 100][random.below(5) as usize];
    let len = random.below(len) as usize;
    (random.below(KEYS as u64) as u8, random.bytes(len))
}

fn apply(model: &mut Model, (key, value): &(u8, Vec<u8>)) {
    if value.is_empty() {
        model.remove(key);
    } else {
        model.insert(*key, value.clone());
    }
}

fn contents(map: &mut Map<'_>) -> Model {
    let get = |key| Some((key, block_on(map.get(key)).unwrap()?));
    (0..KEYS as u8).filter_map(get).collect()
}

fn open(flash: &mut MockFlash) -> Map<'_> {
    block_on(Map::open(flash)).unwrap()
}

/// Everything must still work, for long enough to use each page again, and after a restart.
fn use_further(flash: &mut MockFlash, mut model: Model, random: &mut Random) {
    let mut map = open(flash);
    let erases = map.flash.stats().erases;
    while map.flash.stats().erases <= erases + map.pages.len() as u64 {
        let new = change(random);
        block_on(map.set(new.0, &new.1)).unwrap();
        apply(&mut model, &new);
    }
    assert_eq!(contents(&mut map), model);
    assert_eq!(contents(&mut open(flash)), model);
    assert_eq!(flash.stats().impossible_words, 0);
}

/// Every step of saves that open a page, and of some that do not.
fn cut_every_step(pages: usize) {
    let mut random = Random(pages as u64);
    let mut flash = MockFlash::new(pages * SECTOR_SIZE, 3);
    let mut model = Model::new();
    let (mut opened, mut saves, mut erases, mut heads_left) = (0, 0, 0, 0);
    while opened < 2 * pages + 1 {
        let new = change(&mut random);
        let (before, old) = (flash.clone(), model.clone());
        block_on(open(&mut flash).set(new.0, &new.1)).unwrap();
        apply(&mut model, &new);
        assert_eq!(contents(&mut open(&mut flash)), model);

        saves += 1;
        let opens = flash.stats().erases > before.stats().erases;
        opened += usize::from(opens);
        if !opens && saves % 40 != 0 {
            continue;
        }
        for step in 0..flash.stats().steps - before.stats().steps {
            for seed in 0..seeds(20) {
                let mut cut = before.clone();
                cut.reseed(seed ^ step << 32);
                cut.cut_power_at(Cut::Step(step));
                let result = block_on(open(&mut cut).set(new.0, &new.1));
                assert_eq!(result, Err(Error::Flash(MockError::PowerLost)));
                let (operation, address) = cut.interrupted().unwrap();
                if operation == Operation::Write && seed >= seeds(2) {
                    break;
                }
                cut.power_on();
                if operation == Operation::Erase {
                    erases += 1;
                    let index = (address / SECTOR_SIZE as u32) as u16;
                    let head = Page::<META>::read_head(&mut cut, address, index, FORMAT);
                    heads_left += u32::from(block_on(head).unwrap().is_some());
                }
                // The same save may be interrupted again after the next starts. A start writes
                // nothing, so it cannot be.
                for _ in 0..random.below(3) {
                    let steps = cut.stats().steps;
                    let mut map = open(&mut cut);
                    assert_eq!(map.flash.stats().steps, steps);
                    map.flash.cut_power_at(Cut::Step(random.below(300)));
                    let _ = block_on(map.set(new.0, &new.1));
                    cut.power_on();
                }

                let found = contents(&mut open(&mut cut));
                assert!(found == old || found == model, "step {step}, seed {seed}");
                use_further(&mut cut, found, &mut random);
            }
        }
    }
    println!("{pages} pages: {erases} interrupted erases, {heads_left} left a valid head");
    assert!(erases > 0);
}

#[test]
fn cut_every_step_with_2_pages() {
    cut_every_step(2);
}

#[test]
fn cut_every_step_with_4_pages() {
    cut_every_step(4);
}

/// The power fails again and again while a page is filled. That must not use up any room.
#[test]
fn many_cuts_while_a_page_is_filled() {
    for seed in 0..seeds(4) {
        let pages = 2 + (seed % 2) as usize;
        let mut random = Random(seed);
        let mut flash = MockFlash::new(pages * SECTOR_SIZE, seed);
        let mut model = Model::new();
        // With long values, so that what is copied takes most of a page.
        let long = |random: &mut Random| {
            let len = 170 + random.below(20) as usize;
            (random.below(KEYS as u64) as u8, random.bytes(len))
        };
        let mut opened = 0;
        while opened < 6 {
            let new = long(&mut random);
            let mut whole = flash.clone();
            let before = whole.stats();
            block_on(open(&mut whole).set(new.0, &new.1)).unwrap();
            let steps = whole.stats().steps - before.steps;
            if whole.stats().erases > before.erases {
                opened += 1;
                for _ in 0..60 {
                    // Before the save itself, which takes less than 60 steps.
                    flash.cut_power_at(Cut::Step(random.below(steps - 60)));
                    block_on(open(&mut flash).set(new.0, &new.1)).unwrap_err();
                    flash.power_on();
                    assert_eq!(contents(&mut open(&mut flash)), model);
                }
            }
            block_on(open(&mut flash).set(new.0, &new.1)).unwrap();
            apply(&mut model, &new);
            assert_eq!(contents(&mut open(&mut flash)), model);
        }
        assert_eq!(flash.stats().impossible_words, 0);
    }
}

/// Why a removed key must be noted in a newer page before its page is erased.
#[test]
fn an_interrupted_erase_can_bring_a_removed_value_back() {
    let mut full = MockFlash::new(SECTOR_SIZE, 1);
    let page = block_on(Page::<META>::create(&mut full, 0, FORMAT, &head(2, 0)));
    let mut page = page.unwrap().unwrap();
    for item in [&b"kvalue"[..], b"k"] {
        assert_ne!(block_on(page.append(&mut full, item)), Ok(Append::Failed));
    }

    let mut back = 0;
    for seed in 0..seeds(20_000) {
        let mut flash = full.clone();
        flash.reseed(seed);
        flash.cut_power_at(Cut::Step(0));
        block_on(Page::<META>::erase(&mut flash, 0, LONGEST as u16)).unwrap_err();
        flash.power_on();
        let head = block_on(Page::<META>::read_head(&mut flash, 0, 0, FORMAT));
        if head.unwrap().is_some() {
            let mut page = block_on(Page::load(&mut flash, 0, LONGEST as u16)).unwrap();
            back += u32::from(visit(&mut flash, &mut page).unwrap() == [b"kvalue"]);
        }
    }
    println!("{back} times");
    assert!(back > 0);
}
