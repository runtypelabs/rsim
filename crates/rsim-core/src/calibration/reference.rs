pub(crate) const FAMILY_ERROR_RATE: f64 = 0.05;
pub(crate) const MIN_SOURCES: usize = 6;
pub(crate) const MIN_PAIRS: usize = 10;
pub(crate) const PRUNE_ODDS: f64 = 20.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Claim {
    Better,
    Within(f64),
}

impl Claim {
    pub(crate) fn margin(self) -> Option<f64> {
        match self {
            Self::Better => None,
            Self::Within(margin) => Some(margin),
        }
    }

    pub(crate) fn name(self) -> String {
        match self {
            Self::Better => "better".into(),
            Self::Within(margin) => format!("within_{}pp", (margin * 100.0).round()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Counts {
    pub sources: usize,
    pub harmed: usize,
    pub improved: usize,
    pub gained: usize,
    pub lost: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Approve,
    Regress,
    Abstain,
}

fn binomial_split(n: usize, k: usize, p: f64) -> (f64, f64) {
    if k >= n || p <= 0.0 {
        return (1.0, 0.0);
    }
    if p >= 1.0 {
        return (0.0, 1.0);
    }
    let mode = (((n + 1) as f64) * p).floor().min(n as f64) as usize;
    let odds = p / (1.0 - p);
    let (mut below, mut above) = (0.0_f64, 0.0_f64);
    let mut add = |i: usize, weight: f64| if i <= k { below += weight } else { above += weight };
    add(mode, 1.0);
    let mut weight = 1.0_f64;
    for i in mode..n {
        weight *= (n - i) as f64 / (i + 1) as f64 * odds;
        if weight < f64::MIN_POSITIVE {
            break;
        }
        add(i + 1, weight);
    }
    weight = 1.0;
    for i in (1..=mode).rev() {
        weight *= i as f64 / (n - i + 1) as f64 / odds;
        if weight < f64::MIN_POSITIVE {
            break;
        }
        add(i - 1, weight);
    }
    let total = below + above;
    (below / total, above / total)
}

pub(crate) fn binomial_cdf(n: usize, k: usize, p: f64) -> f64 {
    binomial_split(n, k, p).0
}

pub(crate) fn binomial_sf(n: usize, k: usize, p: f64) -> f64 {
    if k == 0 { 1.0 } else { binomial_split(n, k - 1, p).1 }
}

pub(crate) fn binomial_masses(n: usize, p: f64) -> Vec<f64> {
    let mut masses = vec![0.0; n + 1];
    if p <= 0.0 || p >= 1.0 {
        masses[if p <= 0.0 { 0 } else { n }] = 1.0;
        return masses;
    }
    let mode = (((n + 1) as f64) * p).floor().min(n as f64) as usize;
    let odds = p / (1.0 - p);
    masses[mode] = 1.0;
    for i in mode..n {
        masses[i + 1] = masses[i] * ((n - i) as f64 / (i + 1) as f64 * odds);
    }
    for i in (1..=mode).rev() {
        masses[i - 1] = masses[i] * (i as f64 / (n - i + 1) as f64 / odds);
    }
    let total: f64 = masses.iter().sum();
    masses.iter_mut().for_each(|mass| *mass /= total);
    masses
}

fn bisect(mut low: f64, mut high: f64, below: impl Fn(f64) -> bool) -> f64 {
    for _ in 0..48 {
        let middle = f64::midpoint(low, high);
        if below(middle) { low = middle } else { high = middle }
    }
    f64::midpoint(low, high)
}

pub(crate) fn clopper_pearson(k: usize, n: usize, alpha: f64) -> (f64, f64) {
    let low = if k == 0 { 0.0 } else { bisect(0.0, 1.0, |p| binomial_sf(n, k, p) < alpha / 2.0) };
    let high = if k >= n { 1.0 } else { bisect(0.0, 1.0, |p| binomial_cdf(n, k, p) > alpha / 2.0) };
    (low, high)
}

pub(crate) fn tail(claim: Claim, candidates: usize, adaptive: bool) -> f64 {
    let family = FAMILY_ERROR_RATE / candidates.max(1) as f64 / if adaptive { 2.0 } else { 1.0 };
    match claim {
        Claim::Better => family / 2.0,
        Claim::Within(_) => family,
    }
}

pub(crate) fn approval_p(claim: Claim, tail: f64, counts: Counts) -> f64 {
    match claim {
        Claim::Better => binomial_cdf(counts.improved + counts.harmed, counts.harmed, 0.5),
        Claim::Within(margin) if (1.0 - margin).powf(counts.sources as f64) <= tail => binomial_cdf(counts.sources, counts.harmed, margin),
        Claim::Within(margin) if counts.harmed == 0 => {
            ((1.0 - margin).powf(counts.sources as f64) / 2.0_f64.powf(counts.improved as f64)).min(1.0)
        }
        Claim::Within(_) => 1.0,
    }
}

pub(crate) fn regression_p(claim: Claim, counts: Counts) -> f64 {
    match claim {
        Claim::Better => binomial_cdf(counts.lost + counts.gained, counts.gained, 0.5),
        Claim::Within(margin) if counts.gained == 0 => {
            ((1.0 + margin).powf(counts.sources as f64) / 2.0_f64.powf(counts.lost as f64)).min(1.0)
        }
        Claim::Within(_) => 1.0,
    }
}

pub(crate) fn effective_sources(sizes: &[usize]) -> f64 {
    let (total, squares) = sizes.iter().fold((0.0, 0.0), |(total, squares), size| (total + *size as f64, squares + (*size as f64).powi(2)));
    if squares > 0.0 { total * total / squares } else { 0.0 }
}

pub(crate) fn eligible(sizes: &[usize]) -> bool {
    effective_sources(sizes).round() >= MIN_SOURCES as f64 && sizes.iter().sum::<usize>() >= MIN_PAIRS
}

pub(crate) fn verdict(claim: Claim, tail: f64, counts: Counts, eligible: bool) -> Verdict {
    if eligible && approval_p(claim, tail, counts) <= tail {
        Verdict::Approve
    } else if eligible && regression_p(claim, counts) <= tail {
        Verdict::Regress
    } else {
        Verdict::Abstain
    }
}

pub(crate) fn mean_interval(values: &[f64], tail: f64) -> Option<(f64, f64)> {
    let n = values.len() as f64;
    if values.len() < 2 {
        return None;
    }
    let share = tail / 2.0;
    let mean = values.iter().sum::<f64>() / n;
    let half_width = (2.0 * (1.0 / share).ln() / n).sqrt();
    let wealth = |sign: f64| values.iter().map(|value| 1.0 + sign * value).product::<f64>();
    let low = (mean - half_width).max((share * wealth(1.0)).powf(1.0 / n) - 1.0);
    let high = (mean + half_width).min(1.0 - (share * wealth(-1.0)).powf(1.0 / n));
    Some((low.clamp(-1.0, mean), high.clamp(mean, 1.0)))
}

pub(crate) fn prunes(source_means: &[f64], sizes: &[usize], candidates: usize, looks: usize) -> bool {
    let pooled: f64 = source_means.iter().zip(sizes).map(|(mean, size)| mean * *size as f64).sum();
    let wealth: f64 = source_means.iter().map(|mean| 1.0 - mean / 2.0).product();
    source_means.len() >= MIN_SOURCES
        && effective_sources(sizes) >= MIN_SOURCES as f64
        && pooled < 0.0
        && wealth >= PRUNE_ODDS * candidates.max(1) as f64 * looks.max(1) as f64
}

pub(crate) fn zero_failure_bound(sources: usize, tail: f64) -> f64 {
    1.0 - tail.powf(1.0 / sources as f64)
}

pub(crate) fn compositions(total: usize, parts: usize) -> Vec<Vec<usize>> {
    if parts <= 1 {
        return vec![vec![total; parts]];
    }
    (0..=total).flat_map(|first| compositions(total - first, parts - 1).into_iter().map(move |rest| [vec![first], rest].concat())).collect()
}

pub(crate) fn log_factorials(n: usize) -> Vec<f64> {
    std::iter::once(0.0)
        .chain((1..=n).scan(0.0, |total, i| {
            *total += (i as f64).ln();
            Some(*total)
        }))
        .collect()
}

pub(crate) fn log_multinomial_coefficient(counts: &[usize]) -> f64 {
    let table = log_factorials(counts.iter().sum());
    table[table.len() - 1] - counts.iter().map(|count| table[*count]).sum::<f64>()
}

pub(crate) fn multinomial_mass(log_coefficient: f64, counts: &[usize], probabilities: &[f64]) -> f64 {
    let mut log_mass = log_coefficient;
    for (count, probability) in counts.iter().zip(probabilities) {
        if *count > 0 {
            if *probability <= 0.0 {
                return 0.0;
            }
            log_mass += *count as f64 * probability.ln();
        }
    }
    log_mass.exp()
}

pub(crate) fn decision_probabilities(claim: Claim, tail: f64, sources: usize, pairs_per_source: usize, shares: [f64; 4]) -> (f64, f64) {
    let [harmed, improved, gained, lost] = shares;
    let able = eligible(&vec![pairs_per_source; sources]);
    let table = log_factorials(sources);
    let chance = |first: f64, second: f64, decides: &dyn Fn(usize, usize) -> bool| {
        if !able {
            return 0.0;
        }
        let rest = (1.0 - first - second).max(0.0);
        let mut total = 0.0;
        for a in 0..=sources {
            for b in 0..=sources - a {
                if decides(a, b) {
                    let counts = [a, b, sources - a - b];
                    let coefficient = table[sources] - counts.iter().map(|count| table[*count]).sum::<f64>();
                    total += multinomial_mass(coefficient, &counts, &[first, second, rest]);
                }
            }
        }
        total.min(1.0)
    };
    let approve = chance(harmed, improved, &|harmed, improved| {
        approval_p(claim, tail, Counts { sources, harmed, improved, ..Counts::default() }) <= tail
    });
    let regress = chance(lost, gained, &|lost, gained| regression_p(claim, Counts { sources, lost, gained, ..Counts::default() }) <= tail);
    (approve, regress)
}
