//! A seeded simulation of planning and building, after hyperspool's: random recipe graphs built by
//! the real key code with made-up outputs, then changed at random. Beside the store it keeps a
//! model of what each package was built from, and after every change it checks that a plan builds
//! exactly what the model says has to be: a package built from something it was never built from
//! before, by its recipe or by what its dependencies made, or one whose build is gone; and that
//! everything else is found as it was made. A seed reproduces a run.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::building::{Dry, Why};
use crate::chain::TOOLCHAIN;
use crate::store::{Lab, StorePath, hex};

/// A small, fast generator, so a seed gives the same run everywhere.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

/// One package as the simulation knows it: its recipe, and what its build makes of it.
struct Recipe {
    id: String,
    deps: Vec<String>,
    version: u32,
    /// Whether what it makes depends on what its dependencies made, or only on its recipe, as a
    /// program that only needs another to build does.
    reads_deps: bool,
    /// Whether it makes a `lib` directory, which its dependents' keys read.
    lib: bool,
    /// Changed when it's built again and comes out different, as a build that doesn't reproduce.
    salt: u32,
}

/// A package's output, as its content address, by id.
type Made = BTreeMap<String, String>;

/// A repository of recipes, the store they're built into, and the model of both.
struct World {
    _dir: tempfile::TempDir,
    repository: PathBuf,
    lab: Lab,
    recipes: Vec<Recipe>,
    /// What each package was last built as, by what it was built from: its recipe and what its
    /// dependencies made.
    builds: BTreeMap<String, String>,
}

impl World {
    fn new(rng: &mut Rng, size: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repository = dir.path().to_path_buf();
        fs::create_dir_all(repository.join("recipes")).unwrap();
        fs::write(repository.join("seed.pin"), format!("{}\n", "5".repeat(64))).unwrap();
        let recipe = |id: String, deps, reads_deps, lib| Recipe {
            id,
            deps,
            version: 1,
            reads_deps,
            lib,
            salt: 0,
        };
        let mut recipes: Vec<Recipe> = TOOLCHAIN
            .iter()
            .map(|id| recipe((*id).to_owned(), Vec::new(), true, true))
            .collect();
        for n in 0..size {
            let earlier = recipes.len();
            let deps: BTreeSet<String> = (0..rng.below(4))
                .map(|_| recipes[rng.below(earlier)].id.clone())
                .collect();
            let (reads_deps, lib) = (rng.chance(70), rng.chance(50));
            recipes.push(recipe(
                format!("p{n}"),
                deps.into_iter().collect(),
                reads_deps,
                lib,
            ));
        }
        let world = Self {
            lab: Lab::new(repository.join("work")),
            _dir: dir,
            repository,
            recipes,
            builds: BTreeMap::new(),
        };
        world.write_recipes();
        world
    }

    fn write_recipes(&self) {
        let text: String = self
            .recipes
            .iter()
            .map(|recipe| {
                let deps: Vec<String> = recipe.deps.iter().map(|d| format!("\"{d}\"")).collect();
                format!(
                    "[[package]]\nid = \"{}\"\nscope = \"runtime\"\ntoolchain = \"seed\"\n\
                     wrap = false\nscript = \"make v{} {}\"\ndeps = [{}]\n",
                    recipe.id,
                    recipe.version,
                    if recipe.lib { "lib" } else { "" },
                    deps.join(", ")
                )
            })
            .collect();
        fs::write(self.repository.join("recipes/r.toml"), text).unwrap();
    }

    fn ids(&self) -> Vec<&str> {
        self.recipes.iter().map(|r| r.id.as_str()).collect()
    }

    fn plan(&self) -> Dry {
        Dry::of(&self.lab, &self.repository, &self.ids()).unwrap()
    }

    /// What every package is made as now, and which of them have to be built for it, by the
    /// model: a package is found as last built from the same recipe and dependencies' outputs,
    /// while that build's output is in the store or listed beside it, and built otherwise, or
    /// when `forced`. Recipes are in dependency order.
    fn settle(&mut self, forced: Option<&str>) -> (Made, BTreeSet<String>) {
        let (mut made, mut must) = (Made::new(), BTreeSet::new());
        for recipe in &self.recipes {
            let deps: Vec<&str> = recipe.deps.iter().map(|dep| made[dep].as_str()).collect();
            let from = format!("{} {} {} {deps:?}", recipe.id, recipe.version, recipe.lib);
            let found = self
                .builds
                .get(&from)
                .filter(|address| crate::cache::known(&self.lab, &StorePath::from_hash(address)))
                .filter(|_| forced != Some(recipe.id.as_str()));
            let address = match found {
                Some(address) => address.clone(),
                None => {
                    let address = output_address(recipe, &deps);
                    self.builds.insert(from, address.clone());
                    must.insert(recipe.id.clone());
                    address
                }
            };
            made.insert(recipe.id.clone(), address);
        }
        (made, must)
    }

    /// Builds what a plan says is missing, round after round until nothing is, making each
    /// build's output as `made` says. Gives what was built.
    fn build(&self, made: &Made) -> BTreeSet<String> {
        let mut built = BTreeSet::new();
        for _ in 0..=self.recipes.len() {
            let dry = self.plan();
            let ready: Vec<&String> = dry
                .missing
                .iter()
                .filter(|(_, why)| **why == Why::Nowhere)
                .map(|(id, _)| id)
                .collect();
            if ready.is_empty() {
                assert!(dry.missing.is_empty(), "stuck: {:?}", dry.missing);
                return built;
            }
            for id in ready {
                self.make(id, &dry.built.temporary[id], &made[id]);
                assert!(built.insert(id.clone()), "{id} built twice in one change");
            }
        }
        panic!("building never finished");
    }

    /// What a build under `key` making `address` leaves: its output and its record, as fix-up
    /// writes it.
    fn make(&self, id: &str, key: &StorePath, address: &str) {
        let out = self.lab.on_host(&StorePath::from_hash(address));
        fs::create_dir_all(out.join("share")).unwrap();
        if self
            .recipes
            .iter()
            .any(|recipe| recipe.id == id && recipe.lib)
        {
            fs::create_dir_all(out.join("lib")).unwrap();
        }
        let record = crate::fixup::fixed_record(&self.lab, key, true);
        fs::create_dir_all(record.parent().unwrap()).unwrap();
        fs::write(record, format!("out={address}")).unwrap();
    }

    /// The output each package is recorded as, as a plan finds it.
    fn found(&self) -> Made {
        let dry = self.plan();
        assert!(dry.missing.is_empty(), "{:?}", dry.missing);
        self.ids()
            .into_iter()
            .map(|id| (id.to_owned(), dry.built.paths[id].hash().to_owned()))
            .collect()
    }

    fn store_paths(&self) -> Vec<PathBuf> {
        fs::read_dir(self.lab.work.join("store"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect()
    }
}

/// What building `recipe` makes, where its dependencies made `deps`: the same each time unless
/// it doesn't reproduce, and changed by its dependencies only if it reads them.
fn output_address(recipe: &Recipe, deps: &[&str]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!(
        "{} {} {} {}",
        recipe.id, recipe.version, recipe.lib, recipe.salt
    ));
    if recipe.reads_deps {
        hasher.update(format!("{deps:?}"));
    }
    format!("{}-{}", &hex(&hasher.finalize())[..40], recipe.id)
}

/// Makes one change to `world` and gives what it was, what every package is made as after it,
/// and which packages have to be built for that.
fn change(world: &mut World, rng: &mut Rng) -> (&'static str, Made, BTreeSet<String>) {
    let pick = TOOLCHAIN.len() + rng.below(world.recipes.len() - TOOLCHAIN.len());
    let id = world.recipes[pick].id.clone();
    let what = match rng.below(5) {
        0 => {
            world.recipes[pick].version += 1;
            world.write_recipes();
            "a new version"
        }
        1 => {
            world.recipes[pick].lib = !world.recipes[pick].lib;
            world.write_recipes();
            "a lib directory"
        }
        2 => {
            // Built again elsewhere and come out different: its record names another output.
            world.recipes[pick].salt += 1;
            let key = world.plan().built.temporary[&id].clone();
            let (made, mut must) = world.settle(Some(&id));
            world.make(&id, &key, &made[&id]);
            must.remove(&id);
            return ("a build that didn't reproduce", made, must);
        }
        3 => {
            // An image: the store keeps only some paths, with every listing beside it.
            for path in world.store_paths() {
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                let listed = crate::cache::keep_listing(&world.lab, &StorePath::from_hash(&name));
                assert!(listed.unwrap());
                if rng.chance(60) {
                    fs::remove_dir_all(path).unwrap();
                }
            }
            "an image"
        }
        _ => {
            // Collected: the output and its listing are gone, though the record stays.
            let address = StorePath::from_hash(&world.found()[&id]);
            let _ = fs::remove_dir_all(world.lab.on_host(&address));
            let _ = fs::remove_file(crate::cache::kept_listing(&world.lab, &address));
            "a collected path"
        }
    };
    let (made, must) = world.settle(None);
    (what, made, must)
}

/// Runs seed `seed` over a world of `size` packages through `changes` changes, failing with what
/// went wrong.
fn run(seed: u64, size: usize, changes: usize) -> Result<(), String> {
    let mut rng = Rng::new(seed);
    let mut world = World::new(&mut rng, size);
    let (made, must) = world.settle(None);
    if world.build(&made) != must {
        return Err(format!(
            "seed {seed}: the first build didn't build everything"
        ));
    }
    for step in 0..changes {
        let (what, made, must) = change(&mut world, &mut rng);
        let built = world.build(&made);
        let context = format!("seed {seed}, change {step} ({what})");
        if built != must {
            let missed: Vec<_> = must.difference(&built).collect();
            let extra: Vec<_> = built.difference(&must).collect();
            return Err(format!(
                "{context}: didn't build {missed:?}, built {extra:?} needlessly"
            ));
        }
        if world.found() != made {
            return Err(format!("{context}: found other outputs than were made"));
        }
        if world.plan().built.temporary != world.plan().built.temporary {
            return Err(format!("{context}: two plans worked out different keys"));
        }
    }
    Ok(())
}

#[test]
fn seeds_build_exactly_what_has_to_be_built() {
    let failures: Vec<String> = (1..=40)
        .filter_map(|seed| run(seed, 25, 12).err())
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn a_seed_runs_the_same_twice() {
    let outputs = |seed| {
        let mut rng = Rng::new(seed);
        let mut world = World::new(&mut rng, 15);
        world.settle(None).0
    };
    assert_eq!(outputs(7), outputs(7));
    assert_ne!(outputs(7), outputs(8));
}

#[test]
fn a_record_cut_short_as_the_power_went_has_its_package_built_again() {
    let mut rng = Rng::new(1);
    let mut world = World::new(&mut rng, 5);
    let (made, _) = world.settle(None);
    world.build(&made);
    let key = world.plan().built.temporary["p4"].clone();
    fs::write(crate::fixup::fixed_record(&world.lab, &key, true), "").unwrap();
    assert_eq!(world.build(&made), BTreeSet::from(["p4".to_owned()]));
    assert_eq!(world.found(), made);
}

/// How long a plan takes over `size` packages with everything built, where every key is worked
/// out from the recipes and the store.
fn plan_time(size: usize) -> Duration {
    let mut rng = Rng::new(1);
    let mut world = World::new(&mut rng, size);
    let (made, _) = world.settle(None);
    world.build(&made);
    let started = Instant::now();
    assert!(world.plan().missing.is_empty());
    started.elapsed()
}

#[test]
#[ignore = "a measurement: cargo test --release -p wrath-build --lib sim::plans -- --ignored"]
fn plans_of_large_graphs() {
    for size in [200, 2_000, 20_000] {
        eprintln!("{size} packages: {:?}", plan_time(size));
    }
}
