//! Times an index over folders against a search walk over the same items:
//! `cargo run --release -p furet-core --example bench_index -- <dir>[,<dir>...] [query,query...] [options]`.
//!
//! `--search` runs `Search` with the index's exclusions instead, on the first folder.
//! `--all` leaves out hidden items only, like a plain search (which ranks build output last,
//! where the index doesn't), to compare on the same items.
//! `--compare` checks that both give the same results, typing each query.
//! `--scope <dir>` also times the queries under that folder. `--limit <n>` sets how many results
//! each query returns (1000). Run each mode under `/usr/bin/time -l` for its max RSS.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use furet_core::index::{Exclusions, Index};
use furet_core::search::{Matches, Options, Search};

const QUERIES: &str = "a,re,readme,furet,mainrs,appdelegate,package.json,srcindexts";

fn main() {
  let mut args = std::env::args().skip(1);
  let roots: Vec<PathBuf> = args
    .next()
    .expect("usage: bench_index <dir>[,<dir>...] [query,query...] [--search] [--scope <dir>] [--limit <n>]")
    .split(',')
    .map(PathBuf::from)
    .collect();
  let mut queries = QUERIES.to_owned();
  let (mut baseline, mut compare, mut scope, mut limit) = (false, false, None, 1000);
  let mut exclusions = Exclusions::default();
  while let Some(arg) = args.next() {
    match arg.as_str() {
      "--search" => baseline = true,
      "--compare" => compare = true,
      "--all" => {
        exclusions = Exclusions {
          paths: Vec::new(),
          names: Vec::new(),
          hidden: true,
        }
      }
      "--scope" => scope = args.next().map(PathBuf::from),
      "--limit" => limit = args.next().and_then(|n| n.parse().ok()).unwrap_or(limit),
      _ => queries = arg,
    }
  }
  let queries: Vec<&str> = queries.split(',').collect();
  let start = Instant::now();
  if baseline {
    let search = Search::start_excluding(&roots[0], Options::default(), exclusions.clone()).unwrap();
    search.wait();
    println!(
      "search walk: {} items in {:.2?}, RSS {:.0} MB",
      search.progress().found,
      start.elapsed(),
      rss()
    );
    run(&queries, |query| search.matches(query, limit));
    return;
  }
  let index = Index::build(&roots, exclusions.clone()).unwrap();
  let heap = index.heap_size();
  println!(
    "index build: {} items in {:.2?}; {} folders, {} unique names; RSS {:.0} MB",
    index.len(),
    start.elapsed(),
    heap.folders,
    heap.unique_names,
    rss()
  );
  println!(
    "heap: {:.1} MB (nodes {:.1}, folders {:.1}, names {:.1}), {:.1} bytes per item",
    mb(heap.total()),
    mb(heap.nodes),
    mb(heap.dirs),
    mb(heap.names),
    heap.total() as f64 / index.len() as f64
  );
  if compare {
    let search = Search::start_excluding(&roots[0], Options::default(), exclusions.clone()).unwrap();
    search.wait();
    let mut checked = 0;
    for query in &queries {
      for end in query.char_indices().map(|(i, c)| i + c.len_utf8()) {
        assert_eq!(
          index.matches(&query[..end], limit),
          search.matches(&query[..end], limit),
          "{}",
          &query[..end]
        );
        checked += 1;
      }
    }
    println!("same results as the search for {checked} queries");
    return;
  }
  run(&queries, |query| index.matches(query, limit));
  if let Some(scope) = scope {
    println!("\nunder {}:", scope.display());
    run(&queries, |query| index.matches_in(&scope, query, limit));
  }
}

/// Each query in turn (narrowing when one extends the last, as in bench_search), then each
/// typed one char at a time.
fn run(queries: &[&str], matches: impl Fn(&str) -> Matches) {
  for query in queries {
    let start = Instant::now();
    let found = matches(query);
    let took = start.elapsed();
    println!("  {query}: {} matches in {took:.2?}, RSS {:.0} MB", found.total, rss());
    for path in found.paths.iter().take(3) {
      println!("      {}", path.display());
    }
  }
  let mut keystrokes: Vec<Duration> = Vec::new();
  for query in queries {
    for end in query.char_indices().map(|(i, c)| i + c.len_utf8()) {
      let start = Instant::now();
      matches(&query[..end]);
      keystrokes.push(start.elapsed());
    }
  }
  keystrokes.sort_unstable();
  let mean = keystrokes.iter().sum::<Duration>() / keystrokes.len() as u32;
  println!(
    "  typing them: {} keystrokes, mean {:.2?}, median {:.2?}, p90 {:.2?}, max {:.2?}; RSS {:.0} MB",
    keystrokes.len(),
    mean,
    keystrokes[keystrokes.len() / 2],
    keystrokes[keystrokes.len() * 9 / 10],
    keystrokes[keystrokes.len() - 1],
    rss()
  );
}

/// This process's resident memory now, in MB, as `ps` tells it.
fn rss() -> f64 {
  let pid = std::process::id().to_string();
  std::process::Command::new("ps")
    .args(["-o", "rss=", "-p", &pid])
    .output()
    .ok()
    .and_then(|out| String::from_utf8(out.stdout).ok()?.trim().parse::<f64>().ok())
    .map_or(0.0, |kb| kb / 1024.0)
}

fn mb(bytes: usize) -> f64 {
  bytes as f64 / 1e6
}
