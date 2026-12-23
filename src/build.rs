use crate::{
    agnss::Origin,
    cache::{self, Manifest, Source},
    orbit,
    policy::{Flavor, Plan, Role, System},
    record::{self, Epoch},
    rinex::Broadcast,
    seed::{Acceleration, Satellite, Seed, State},
    sp3::{Antex, Sp3},
    time::Instant,
};
use anyhow::{Context, Result, anyhow, ensure};
use rayon::prelude::*;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

#[derive(Default)]
pub struct Inputs {
    pub sources: Vec<Source>,
    pub seed: Option<Seed>,
    pub satellites: BTreeMap<System, BTreeMap<u8, Satellite>>,
    pub acceleration: Option<Acceleration>,
    pub broadcast: Broadcast,
    pub health: Broadcast,
    pub health_snapshot: Vec<u8>,
    pub predictions: BTreeMap<Role, Sp3>,
    pub antex: Option<Antex>,
    pub raw: BTreeMap<Role, Vec<Vec<u8>>>,
    pub ionosphere: Option<crate::rinex::Klobuchar>,
}

impl Inputs {
    pub fn provider_names(&self, provider: &str) -> Vec<String> {
        if self.uses_broadcast(provider) {
            return vec!["brdc".into()];
        }
        if let Some(role) = Self::role(provider) {
            self.sources
                .iter()
                .filter(|s| s.role == role)
                .map(|s| s.provider.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect()
        } else {
            vec![provider.into()]
        }
    }
    pub fn load(
        cache_root: &Path,
        manifest: Option<&Path>,
        flavor: Flavor,
        systems: &[System],
        agnss: bool,
        local: &BTreeMap<Role, Vec<PathBuf>>,
    ) -> Result<Self> {
        let mut inputs = Self::default();
        let required = Plan::new(flavor, systems, agnss).sources;
        let path = manifest
            .map(Path::to_path_buf)
            .unwrap_or_else(|| cache_root.join(crate::fetch::manifest_name(flavor)));
        if path.exists() {
            let m: Manifest = serde_json::from_slice(&cache::read(&path)?)?;
            ensure!(
                m.version == 1 && m.flavor == flavor,
                "manifest version or flavor differs from request"
            );
            for source in m.sources {
                if local.contains_key(&source.role) || !required.contains(&source.role) {
                    continue;
                }
                inputs.add_source(source.role, cache::load_source(cache_root, &source)?)?;
                inputs.sources.push(source);
            }
        } else {
            ensure!(manifest.is_none(), "explicit manifest does not exist");
        }
        for (&role, paths) in local {
            ensure!(
                required.contains(&role),
                "source override is not used by this plan: {role:?}"
            );
            for path in paths {
                let bytes = cache::read(path)?;
                inputs.sources.push(Source {
                    role,
                    provider: crate::fetch::provider(role).into(),
                    url: format!("local:{}", path.display()),
                    sha256: cache::hash(&bytes),
                    bytes: bytes.len(),
                    fetched_at: Instant::now().0.to_rfc3339(),
                    etag: None,
                    last_modified: None,
                    coverage: crate::fetch::inspect(role, &bytes)?,
                    version: None,
                });
                inputs.add_source(role, bytes)?;
            }
        }
        for role in required {
            ensure!(
                inputs.sources.iter().any(|source| source.role == role)
                    || matches!(
                        role,
                        Role::Prediction
                            | Role::BdsPrediction
                            | Role::QzsPrediction
                            | Role::Ionosphere
                            | Role::GalileoAlmanac
                    ),
                "required source is absent: {role:?}"
            );
        }
        if let Some(seed) = &inputs.seed {
            for &system in systems {
                inputs.satellites.insert(system, seed.nav(system)?);
            }
            if systems.contains(&System::Glonass) {
                inputs.acceleration = Some(Acceleration::parse(seed)?);
            }
        }
        Ok(inputs)
    }

    fn add_source(&mut self, role: Role, bytes: Vec<u8>) -> Result<()> {
        match role {
            Role::Seed => {
                ensure!(self.seed.is_none(), "supply one seed");
                self.seed = Some(Seed::parse(&bytes)?);
            }
            Role::Broadcast => {
                self.broadcast.add(&bytes)?;
                let mut health = Broadcast::default();
                health.add(&bytes)?;
                self.health = health;
                self.health_snapshot = bytes;
            }
            Role::Prediction | Role::BdsPrediction | Role::QzsPrediction => {
                self.predictions.entry(role).or_default().add(&bytes)?;
            }
            Role::Antex => {
                ensure!(self.antex.is_none(), "supply one ANTEX file");
                self.antex = Some(Antex::parse(&bytes)?);
            }
            Role::Ionosphere => {
                ensure!(self.ionosphere.is_none(), "supply one ionosphere file");
                let mut header = Broadcast::default();
                header.add(&bytes)?;
                self.ionosphere = Some(
                    header
                        .klobuchar
                        .context("no GPS Klobuchar coefficients in the RINEX file")?,
                );
            }
            Role::Agnss | Role::GpsAlmanac | Role::GalileoAlmanac | Role::QzsAlmanac => {
                self.raw.entry(role).or_default().push(bytes);
            }
        }
        Ok(())
    }

    pub fn role(provider: &str) -> Option<Role> {
        match provider {
            "code5d" => Some(Role::Prediction),
            "wum-nrt" => Some(Role::BdsPrediction),
            "qzu" => Some(Role::QzsPrediction),
            _ => None,
        }
    }

    pub fn agnss_origin(&self, flavor: Flavor) -> Origin<'_> {
        match flavor {
            Flavor::Huawei | Flavor::HuaweiPlus => Origin::Huawei(&self.broadcast),
            Flavor::OpenPlus | Flavor::Open => Origin::Open,
        }
    }

    fn uses_broadcast(&self, provider: &str) -> bool {
        provider == "code5d" && !self.predictions.contains_key(&Role::Prediction)
    }

    fn ids(&self, system: System, provider: &str) -> BTreeSet<u8> {
        if self.uses_broadcast(provider) {
            self.broadcast
                .records
                .keys()
                .filter(|k| k.0 == system)
                .map(|k| k.1)
                .collect()
        } else if provider == "hiee" {
            self.satellites
                .get(&system)
                .map(|s| s.keys().copied().collect())
                .unwrap_or_default()
        } else if let Some(sp3) = Self::role(provider).and_then(|r| self.predictions.get(&r)) {
            sp3.satellites
                .keys()
                .filter(|k| k.0 == system)
                .map(|k| k.1)
                .collect()
        } else {
            BTreeSet::new()
        }
    }

    fn seed_state(&self, system: System, id: u8, time: f64) -> Result<State> {
        let satellite = self
            .satellites
            .get(&system)
            .and_then(|s| s.get(&id))
            .context("satellite absent from seed")?;
        let arc = satellite
            .arc_at(time)
            .context("seed does not cover sample")?;
        ensure!(
            satellite.health == 0 && arc.flag == 0,
            "seed satellite or arc is unhealthy"
        );
        arc.evaluate(time)
    }

    fn flagged_seed_state(&self, system: System, id: u8, time: f64) -> Option<Result<State>> {
        let satellite = self.satellites.get(&system)?.get(&id)?;
        let arc = satellite.arc_at(time)?;
        (arc.flag != 0).then(|| {
            ensure!(satellite.health == 0, "seed satellite is unhealthy");
            arc.evaluate(time)
        })
    }

    fn state(&self, system: System, id: u8, time: f64, provider: &str) -> Result<State> {
        if self.uses_broadcast(provider) {
            let nav = self
                .broadcast
                .nearest(system, id, time)
                .context("broadcast fallback has no fresh epoch")?;
            ensure!(nav.healthy(), "broadcast fallback is unhealthy");
            nav.state(time)
        } else if provider == "hiee" {
            self.seed_state(system, id, time)
        } else {
            let role = Self::role(provider).context("unknown orbit provider")?;
            let state = self
                .predictions
                .get(&role)
                .context("prediction source absent")?
                .state((system, id), time)?;
            self.antex
                .as_ref()
                .context("ANTEX absent")?
                .correct((system, id), time, state)
        }
    }

    pub fn klobuchar(
        &self,
    ) -> Result<Option<(crate::rtcm::Message, crate::agnss::KlobucharSource)>> {
        let (message, role, day) = if let Some(klobuchar) = &self.ionosphere {
            (crate::agnss::ionosphere(klobuchar), Role::Ionosphere, true)
        } else if let Some(gps_ion) = self.seed.as_ref().and_then(|s| s.fields.get("gpsIon")) {
            (crate::agnss::seed_ionosphere(gps_ion)?, Role::Seed, false)
        } else {
            return Ok(None);
        };
        let source = self
            .sources
            .iter()
            .find(|source| source.role == role)
            .context("Klobuchar source is not in the manifest")?;
        let raw = crate::agnss::raw_coefficients(&message)?;
        Ok(Some((
            message,
            crate::agnss::KlobucharSource {
                provider: source.provider.clone(),
                url: source.url.clone(),
                sha256: source.sha256.clone(),
                day: day
                    .then(|| crate::agnss::daily_file_day(&source.url))
                    .flatten(),
                raw,
            },
        )))
    }

    pub fn substitution_notes(&self) -> Vec<String> {
        self.sources
            .iter()
            .filter(|source| crate::fetch::BKG_SUBSTITUTES.contains(&source.provider.as_str()))
            .map(|source| {
                format!(
                    "{}: BKG is not available; {} gives {}",
                    format!("{:?}", source.role).to_lowercase(),
                    source.provider,
                    crate::report::published_name(source)
                )
            })
            .collect()
    }

    pub fn health_source(&self) -> Option<&Source> {
        self.sources
            .iter()
            .rev()
            .find(|source| source.role == Role::Broadcast)
    }

    fn screen_health(&self, system: System, id: u8, at: Instant) -> Result<()> {
        let nav = self
            .health
            .newest(system, id, at.gps() as f64)
            .context("absent from the fresh broadcast snapshot")?;
        ensure!(
            nav.healthy(),
            "unhealthy in the broadcast snapshot record of {}",
            Instant::from_gps(nav.epoch as i64)?.0.to_rfc3339()
        );
        Ok(())
    }

    fn covers(&self, system: System, provider: &str, start: f64, end: f64, at: Instant) -> bool {
        let ids: Vec<_> = self
            .ids(system, provider)
            .into_iter()
            .filter(|&id| self.screen_health(system, id, at).is_ok())
            .collect();
        !ids.is_empty()
            && ids.into_iter().all(|id| {
                self.predictions
                    .get(&Self::role(provider).unwrap())
                    .and_then(|p| p.window((system, id)))
                    .is_some_and(|(a, b)| a <= start && b >= end)
            })
    }

    fn clock_alignment(
        &self,
        system: System,
        provider: &str,
        time: f64,
        at: Instant,
    ) -> Result<Option<f64>> {
        if system != System::Bds || Self::role(provider) != Some(Role::BdsPrediction) {
            return Ok(None);
        }
        let build_time = at.gps() as f64;
        let reference_time = if self.seed.is_some() {
            time
        } else {
            build_time
        };
        let mut offsets: Vec<f64> = self
            .ids(system, provider)
            .into_iter()
            .filter_map(|id| {
                let reference = if self.seed.is_some() {
                    self.seed_state(system, id, reference_time).ok()?.clock
                } else {
                    let nav = self.broadcast.nearest(system, id, reference_time)?;
                    nav.healthy().then_some(())?;
                    nav.state(reference_time).ok()?.clock
                };
                let tgd1 = self
                    .broadcast
                    .nearest(system, id, build_time)?
                    .get("tgd1")
                    .ok()?;
                let candidate = self.state(system, id, reference_time, provider).ok()?.clock
                    + bds_b3_clock_shift(tgd1);
                Some(reference - candidate)
            })
            .collect();
        ensure!(
            !offsets.is_empty(),
            "no common BeiDou clocks to align {provider}"
        );
        offsets.sort_by(f64::total_cmp);
        Ok(Some(offsets[offsets.len() / 2]))
    }
}

fn bds_b3_clock_shift(tgd1: f64) -> f64 {
    let gamma = (1561.098_f64 / 1268.52).powi(2);
    gamma / (gamma - 1.0) * tgd1
}

#[derive(Serialize)]
pub struct EpochReport {
    pub system: System,
    pub time: i64,
    pub orbit: String,
    pub clock: String,
    pub actual_orbit_providers: Vec<String>,
    pub actual_clock_providers: Vec<String>,
    pub source_hashes: Vec<String>,
    pub counts: Vec<usize>,
    pub fit_sigma_max_m: f64,
    pub quantized_sigma_max_m: f64,
    pub clock_alignment_ns: Option<f64>,
    pub removals: Vec<String>,
    pub screen_distances_m: BTreeMap<u8, f64>,
    pub envelope_removals: Vec<String>,
}

const SNAPSHOT_LAG_NOTE_S: f64 = 2700.0;

const SNAPSHOT_REACH_S: f64 = 7200.0;

fn newest_epoch(snapshot: &Broadcast, system: System) -> Option<f64> {
    snapshot
        .records
        .iter()
        .filter(|((s, _), _)| *s == system)
        .flat_map(|(_, records)| records)
        .map(|record| record.epoch)
        .max_by(f64::total_cmp)
}

pub fn ensure_snapshot_reach(snapshot: &Broadcast, at: Instant, systems: &[System]) -> Result<()> {
    let now = at.gps() as f64;
    for &system in systems {
        ensure!(
            newest_epoch(snapshot, system).is_some_and(|newest| now - newest <= SNAPSHOT_REACH_S),
            "broadcast snapshot: no {} record in the {:.0} min before the build",
            system.name(),
            SNAPSHOT_REACH_S / 60.0
        );
    }
    Ok(())
}

pub fn stale_snapshot_notes(snapshot: &Broadcast, at: Instant) -> Vec<String> {
    let now = at.gps() as f64;
    [System::Gps, System::Glonass]
        .into_iter()
        .filter_map(|system| {
            let newest = newest_epoch(snapshot, system)?;
            (now - newest > SNAPSHOT_LAG_NOTE_S).then(|| {
                format!(
                    "broadcast snapshot: the newest {} record is {:.0} min older than the build",
                    system.name(),
                    (now - newest) / 60.0
                )
            })
        })
        .collect()
}

pub struct Products {
    pub files: BTreeMap<String, Vec<u8>>,
    pub epochs: Vec<EpochReport>,
    pub notes: Vec<String>,
    pub screened: usize,
    pub agnss_glonass_omitted: Option<usize>,
    pub agnss_bds_omitted: Option<usize>,
    pub klobuchar: Option<crate::agnss::KlobucharSource>,
}

fn clock_fit(samples: &[(f64, State)]) -> Result<[f64; 3]> {
    let matrix = nalgebra::DMatrix::from_fn(samples.len(), 2, |i, j| {
        (samples[i].0 / 3600.0).powi(j as i32)
    });
    let clocks =
        nalgebra::DVector::from_iterator(samples.len(), samples.iter().map(|(_, s)| s.clock));
    let solution = (matrix.transpose() * &matrix)
        .lu()
        .solve(&(matrix.transpose() * clocks))
        .context("singular clock fit")?;
    Ok([solution[0], solution[1] / 3600.0, 0.0])
}

fn sample_offsets(system: System) -> Vec<f64> {
    if system == System::Glonass {
        (0..system.subblocks())
            .map(|block| 900.0 * block as f64 - 3600.0)
            .collect()
    } else {
        (-24..=24).map(|i| f64::from(i) * 300.0).collect()
    }
}

fn horizon_width(system: System) -> f64 {
    sample_offsets(system)
        .into_iter()
        .fold(0.0, |width, offset| width.max(offset.abs()))
}

fn kepler(
    inputs: &Inputs,
    system: System,
    id: u8,
    time: f64,
    (provider, clock_alignment): (&str, f64),
    fit_limit: f64,
    at: Instant,
) -> Result<(Vec<u8>, f64, f64)> {
    let toe = (time - if system == System::Bds { 14.0 } else { 0.0 }).rem_euclid(604800.0);
    let center = inputs.state(system, id, time, provider)?;
    let start = orbit::initial(&center, toe, system)?;
    let geo = orbit::is_geo(system, &start);
    let start = if geo {
        orbit::initial_geo(&center, toe)?
    } else {
        start
    };
    let samples: Vec<_> = sample_offsets(system)
        .into_iter()
        .map(|dt| Ok((dt, inputs.state(system, id, time + dt, provider)?)))
        .collect::<Result<_>>()?;
    let positions: Vec<_> = samples.iter().map(|(dt, s)| (*dt, s.position)).collect();
    let fit = orbit::fit(&positions, toe, system, start, geo)?;
    ensure!(
        fit.sigma <= fit_limit,
        "fit sigma {:.3} m exceeds limit",
        fit.sigma
    );
    let delay = if provider == "hiee" {
        [inputs.satellites[&system][&id].tgd, 0.0]
    } else {
        let nav = inputs
            .broadcast
            .nearest(system, id, at.gps() as f64)
            .context("broadcast delay missing")?;
        [
            nav.get(match system {
                System::Bds => "tgd1",
                System::Galileo => "bgd_e5a",
                _ => "tgd",
            })?,
            0.0,
        ]
    };
    let mut clock = clock_fit(&samples)?;
    if system == System::Bds && provider != "hiee" {
        clock[0] += bds_b3_clock_shift(delay[0]);
    }
    clock[0] += clock_alignment;
    let values = orbit::record_values(system, id, time, &fit.parameters, clock, delay);
    let bytes = record::encode(system, &values)?;
    let values = record::decode(system, &bytes)?;
    record::validate(system, &values)?;
    record::validate_envelope(system, &values)?;
    let p = orbit::parameters(&values)?;
    let mut residual = 0.0;
    for (dt, state) in &samples {
        let xyz = orbit::position(&p, *dt, toe, system, geo)?;
        residual += (0..3)
            .map(|i| (xyz[i] - state.position[i]).powi(2))
            .sum::<f64>();
    }
    let quantized = (residual / (3 * samples.len() - 15) as f64).sqrt();
    ensure!(
        quantized <= fit_limit + 0.5,
        "quantized sigma {quantized:.3} m exceeds limit plus 0.5 m"
    );
    Ok((bytes, fit.sigma, quantized))
}

fn glonass(
    inputs: &Inputs,
    id: u8,
    index: i64,
    subblock: usize,
    provider: &str,
    clock: &str,
    at: Instant,
) -> Result<Vec<u8>> {
    let leap = inputs
        .seed
        .as_ref()
        .map(|s| i64::from(s.leap))
        .unwrap_or(at.gps() - (at.0.timestamp() - crate::time::GPS_EPOCH_UNIX));
    let time = index as f64 + sample_offsets(System::Glonass)[subblock] + leap as f64;
    let state = inputs.state(System::Glonass, id, time, provider)?;
    let clock_state = if clock == provider {
        state.clone()
    } else {
        inputs.seed_state(System::Glonass, id, time)?
    };
    let acceleration = if provider == "hiee" {
        inputs.acceleration.as_ref().and_then(|a| a.at(id, time))
    } else {
        None
    };
    let acceleration = acceleration.unwrap_or_else(|| {
        let model = orbit::glonass_acceleration(state.position, state.velocity);
        std::array::from_fn(|i| state.acceleration[i] - model[i])
    });
    let mut values = record::zero_values(System::Glonass);
    for (name, value) in [
        ("slot", f64::from(id - 1)),
        ("t_b", (time - leap as f64 + 10800.0).rem_euclid(86400.0)),
        ("tau_n", -clock_state.clock),
        ("flag", 1.0),
    ] {
        values.insert(name.into(), value);
    }
    for (i, axis) in ["x", "y", "z"].into_iter().enumerate() {
        values.insert(axis.into(), state.position[i] / 1000.0);
        values.insert(format!("v{axis}"), state.velocity[i] / 1000.0);
        values.insert(format!("a{axis}"), acceleration[i] / 1000.0);
    }
    record::truncate(System::Glonass, &mut values);
    record::validate(System::Glonass, &values)?;
    record::encode(System::Glonass, &values)
}

pub fn assemble(
    inputs: &Inputs,
    flavor: Flavor,
    systems: &[System],
    agnss: bool,
    at: Instant,
    fit_limit: f64,
) -> Result<Products> {
    ensure!(
        fit_limit.is_finite() && fit_limit > 0.0,
        "fit limit must be positive"
    );
    let plan = Plan::new(flavor, systems, agnss);
    let mut product = Products {
        files: BTreeMap::new(),
        epochs: Vec::new(),
        notes: Vec::new(),
        screened: 0,
        agnss_glonass_omitted: None,
        agnss_bds_omitted: None,
        klobuchar: None,
    };
    product
        .notes
        .extend(stale_snapshot_notes(&inputs.health, at));
    product.notes.extend(inputs.substitution_notes());
    if let Some(seed) = &inputs.seed {
        ensure!(
            seed.brackets(at.gps() as f64, (at.gps() + 43200) as f64),
            "seed is stale or has less than 12 hours left"
        );
        for &system in systems {
            let grid = at.grid(system);
            ensure!(
                seed.brackets((grid[0] - 7200) as f64, (grid[35] + 7200) as f64),
                "seed does not bracket the complete sample grid"
            );
        }
        let (extra, notes) = crate::extra::build(seed)?;
        ensure!(
            !notes.iter().any(|n| n.contains("inconsistent")),
            "seed EXTRA has inconsistent counts: {}",
            notes.join("; ")
        );
        product.notes.extend(notes);
        product.files.insert("HW_PGNSS_EXTRA".into(), extra);
        let padding_bits: usize = inputs
            .satellites
            .values()
            .flat_map(|s| s.values())
            .flat_map(|s| &s.arcs)
            .map(|a| a.padding_bits)
            .sum();
        if padding_bits > 0 {
            product.notes.push(format!(
                "QZSS: final seed coefficient uses {padding_bits} zero padding bits"
            ));
        }
    } else {
        let klobuchar = inputs.klobuchar()?;
        let (extra, notes) = crate::almanac::build(
            &inputs.raw[&Role::GpsAlmanac][0],
            inputs
                .raw
                .get(&Role::GalileoAlmanac)
                .and_then(|raw| raw.first())
                .map(Vec::as_slice),
            &inputs.broadcast,
            klobuchar.as_ref().map(|(message, _)| message),
            at,
        )?;
        product.files.insert("HW_PGNSS_EXTRA".into(), extra);
        product.notes.extend(notes);
    }
    if agnss {
        let bytes = if matches!(flavor, Flavor::Huawei | Flavor::HuaweiPlus) {
            crate::seed::decompress(&inputs.raw[&Role::Agnss][0])?.into_owned()
        } else {
            let klobuchar = inputs.klobuchar()?;
            let (bytes, notes, omitted) = crate::agnss::build(
                &inputs.broadcast,
                systems,
                at,
                klobuchar.as_ref().map(|(message, _)| message),
            )?;
            product.notes.extend(notes);
            product.agnss_glonass_omitted = omitted.get(&System::Glonass).copied();
            product.agnss_bds_omitted = omitted.get(&System::Bds).copied();
            product.klobuchar = klobuchar.map(|(_, source)| source);
            bytes
        };
        product.notes.extend(crate::agnss::validate_fresh(
            &bytes,
            at,
            inputs.agnss_origin(flavor),
        )?);
        product.files.insert("HW_AGNSS_RTCM_33".into(), bytes);
    }
    for &system in systems {
        let name = format!("HW_PGNSS_{}", system.name());
        let policy = &plan.products[&name];
        let mut tail = false;
        let schedule: Vec<_> = at
            .grid(system)
            .into_iter()
            .map(|time| {
                let width = horizon_width(system);
                let orbit = if let Some(fallback) = policy.beyond_horizon {
                    if tail
                        || !inputs.covers(
                            system,
                            policy.orbit,
                            time as f64 - width,
                            time as f64 + width,
                            at,
                        )
                    {
                        tail = true;
                        fallback
                    } else {
                        policy.orbit
                    }
                } else {
                    policy.orbit
                };
                let clock = if orbit != policy.orbit {
                    orbit
                } else {
                    policy.clock
                };
                (time, orbit, clock)
            })
            .collect();
        let results: Vec<Result<_>> = schedule
            .par_iter()
            .map(|&(time, orbit, clock)| {
                let hashes = inputs
                    .sources
                    .iter()
                    .filter(|s| {
                        s.role == Role::Broadcast
                            || s.role == Role::Antex
                            || Some(s.role) == Inputs::role(orbit)
                            || s.role == Role::Seed && (orbit == "hiee" || clock == "hiee")
                    })
                    .map(|s| s.sha256.clone())
                    .collect();
                let mut report = EpochReport {
                    system,
                    time,
                    orbit: orbit.into(),
                    clock: clock.into(),
                    actual_orbit_providers: inputs.provider_names(orbit),
                    actual_clock_providers: inputs.provider_names(clock),
                    source_hashes: hashes,
                    counts: Vec::new(),
                    fit_sigma_max_m: 0.0,
                    quantized_sigma_max_m: 0.0,
                    clock_alignment_ns: None,
                    removals: Vec::new(),
                    screen_distances_m: BTreeMap::new(),
                    envelope_removals: Vec::new(),
                };
                let alignment = inputs.clock_alignment(system, clock, time as f64, at);
                if let Ok(Some(offset)) = alignment {
                    report.clock_alignment_ns = Some(offset * 1e9);
                }
                let mut blocks = Vec::new();
                let mut screened_ids = BTreeSet::new();
                for id in inputs.ids(system, orbit) {
                    let screen = (|| -> Result<f64> {
                        inputs.screen_health(system, id, at)?;
                        let now = at.gps() as f64;
                        let reference = inputs
                            .broadcast
                            .nearest_any_message(system, id, now)
                            .context("absent from fresh broadcast")?
                            .state(now)?;
                        let flagged = (orbit == "hiee")
                            .then(|| inputs.flagged_seed_state(system, id, now))
                            .flatten();
                        let candidate = match flagged {
                            Some(state) => state?,
                            None => inputs.state(system, id, now, orbit)?,
                        };
                        let distance = (0..3)
                            .map(|i| (reference.position[i] - candidate.position[i]).powi(2))
                            .sum::<f64>()
                            .sqrt();
                        ensure!(
                            distance <= 200.0,
                            "independent broadcast position differs by {distance:.1} m"
                        );
                        Ok(distance)
                    })();
                    match screen {
                        Ok(distance) => {
                            screened_ids.insert(id);
                            report
                                .screen_distances_m
                                .insert(id, (distance * 1000.0).round() / 1000.0);
                        }
                        Err(e) => report.removals.push(format!("{id}: {e:#}")),
                    }
                }
                for block in 0..system.subblocks() {
                    let mut records = Vec::new();
                    for &id in &screened_ids {
                        let result = if system == System::Glonass {
                            glonass(inputs, id, time, block, orbit, clock, at)
                                .map(|b| (b, 0.0, 0.0))
                        } else {
                            match &alignment {
                                Ok(offset) => kepler(
                                    inputs,
                                    system,
                                    id,
                                    time as f64,
                                    (orbit, offset.unwrap_or(0.0)),
                                    fit_limit,
                                    at,
                                ),
                                Err(e) => Err(anyhow!("{e:#}")),
                            }
                        };
                        match result {
                            Ok((bytes, sigma, quantized)) => {
                                records.push(bytes);
                                report.fit_sigma_max_m = report.fit_sigma_max_m.max(sigma);
                                report.quantized_sigma_max_m =
                                    report.quantized_sigma_max_m.max(quantized);
                            }
                            Err(e) => {
                                let removal = format!("{id} block {block}: {e:#}");
                                if e.chain().any(|c| c.is::<crate::record::OutsideEnvelope>()) {
                                    report.envelope_removals.push(removal);
                                } else {
                                    report.removals.push(removal);
                                }
                            }
                        }
                    }
                    report.counts.push(records.len());
                    blocks.push(records);
                }
                Ok((
                    Epoch {
                        time: u32::try_from(time)?,
                        blocks,
                    },
                    report,
                    screened_ids.len(),
                ))
            })
            .collect();
        let mut epochs = Vec::with_capacity(results.len());
        for result in results {
            let (epoch, report, screened) = result?;
            epochs.push(epoch);
            product.epochs.push(report);
            product.screened += screened;
        }
        product
            .files
            .insert(name, record::container(system, &epochs)?);
    }
    Ok(product)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn broadcast(af0: f64, tgd1: f64) -> Vec<u8> {
        let fields = [
            0.0, 0.0, 4e-9, 1.0, 0.0, 1e-3, 0.0, 5282.6, 432_000.0, 0.0, 1.0, 0.0, 0.96, 0.0, 0.5,
            -7e-9, 0.0, 0.0, 1082.0, 0.0, 2.0, 0.0, tgd1, 0.0, 432_000.0, 0.0, 0.0, 0.0,
        ];
        let mut text = format!(
            "{:9}{:51}RINEX VERSION / TYPE\n{:60}END OF HEADER\nC06 2026 09 25 00 00 00{af0:19.12E}{:19.12E}{:19.12E}\n",
            "3.05", "", "", 0.0, 0.0
        );
        for line in fields.chunks(4) {
            text.push_str("    ");
            for value in line {
                text.push_str(&format!("{value:19.12E}"));
            }
            text.push('\n');
        }
        text.into_bytes()
    }

    fn prediction(clock: f64, first_minute: i32, steps: i32) -> Vec<u8> {
        let mut text = String::from("#dP\n");
        for step in 0..steps {
            let minutes = first_minute + step * 5;
            let day = 24 + minutes / (24 * 60);
            let minutes = minutes % (24 * 60);
            text.push_str(&format!(
                "* 2026 09 {day:02} {:02} {:02} 00.0\nPC06{:14.6}{:14.6}{:14.6}{:14.6}\n",
                minutes / 60,
                minutes % 60,
                20_000.0,
                10_000.0,
                15_000.0,
                clock * 1e6
            ));
        }
        text.into_bytes()
    }

    fn antex() -> Vec<u8> {
        [
            (String::new(), "START OF ANTENNA"),
            (format!("{:20}{:20}", "", "C06"), "TYPE / SERIAL NO"),
            ("C02".into(), "START OF FREQUENCY"),
            ("0 0 1000".into(), "NORTH / EAST / UP"),
            ("C06".into(), "START OF FREQUENCY"),
            ("0 0 1000".into(), "NORTH / EAST / UP"),
            (String::new(), "END OF ANTENNA"),
        ]
        .into_iter()
        .map(|(data, label)| format!("{data:60}{label}\n"))
        .collect::<String>()
        .into_bytes()
    }

    #[test]
    fn horizon_covers_every_sample_of_a_record() {
        for system in System::ALL {
            let width = horizon_width(system);
            let expected = if system == System::Glonass {
                3600.0
            } else {
                7200.0
            };
            assert_eq!(width, expected, "{system:?}");
            assert!(sample_offsets(system).iter().all(|dt| dt.abs() <= width));
        }
        assert_eq!(sample_offsets(System::Gps).len(), 49);
    }

    #[test]
    fn a_snapshot_must_reach_the_build_for_every_constellation() -> Result<()> {
        let mut snapshot = Broadcast::default();
        snapshot.add(&broadcast(1e-4, 5e-9))?;
        let inside = Instant::parse("2026-09-25T01:59:00Z")?;
        let outside = Instant::parse("2026-09-25T02:01:00Z")?;
        ensure_snapshot_reach(&snapshot, inside, &[System::Bds])?;
        let late = ensure_snapshot_reach(&snapshot, outside, &[System::Bds])
            .err()
            .context("an old BeiDou snapshot was accepted")?;
        assert!(
            late.to_string()
                .contains("no BDS record in the 120 min before the build")
        );
        assert!(ensure_snapshot_reach(&snapshot, inside, &[System::Bds, System::Gps]).is_err());
        Ok(())
    }

    #[test]
    fn prediction_ending_inside_the_fit_window_does_not_cover_the_record() -> Result<()> {
        let mut inputs = Inputs::default();
        inputs.broadcast.add(&broadcast(1e-4, 5e-9))?;
        inputs.health.add(&broadcast(1e-4, 5e-9))?;
        inputs
            .predictions
            .entry(Role::BdsPrediction)
            .or_default()
            .add(&prediction(0.0, 20 * 60, 97))?;
        let at = Instant::parse("2026-09-25T00:00:00Z")?;
        let (start, end) = inputs.predictions[&Role::BdsPrediction]
            .window((System::Bds, 6))
            .context("prediction window")?;
        let width = horizon_width(System::Bds);
        let covered =
            |time: f64| inputs.covers(System::Bds, "wum-nrt", time - width, time + width, at);
        assert!(covered(start + width));
        for end_after_record in [3600.0, 5400.0, 7199.0] {
            assert!(!covered(end - end_after_record), "{end_after_record}");
        }
        Ok(())
    }

    #[test]
    fn bds_prediction_clocks_align_to_broadcast_without_a_seed() -> Result<()> {
        let (af0, tgd1, common_mode) = (1e-4, 5e-9, -24.76e-9);
        let mut inputs = Inputs::default();
        inputs.broadcast.add(&broadcast(af0, tgd1))?;
        inputs
            .predictions
            .entry(Role::BdsPrediction)
            .or_default()
            .add(&prediction(
                af0 - bds_b3_clock_shift(tgd1) + common_mode,
                23 * 60,
                25,
            ))?;
        inputs.antex = Some(Antex::parse(&antex())?);
        let at = Instant::parse("2026-09-25T00:00:00Z")?;
        let alignment = inputs
            .clock_alignment(System::Bds, "wum-nrt", 0.0, at)?
            .context("alignment missing")?;
        assert!((alignment + common_mode).abs() < 1e-11, "{alignment:e}");
        assert_eq!(inputs.clock_alignment(System::Bds, "hiee", 0.0, at)?, None);
        assert_eq!(
            inputs.clock_alignment(System::Gps, "code5d", 0.0, at)?,
            None
        );
        Ok(())
    }
}
