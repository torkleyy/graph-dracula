//! Functions of many numbers at once. The ones of the system take one at a time. Those here only have steps that the
//! compiler does for several numbers together, and leave numbers that need more care to the system. Results may differ
//! from those of the system in the last digit of the 16 that a number has.

/// How many numbers go through all steps before the next ones.
const PART: usize = 128;

/// A number plus this has no room for a fraction, and its lowest bits are the whole number.
const ROUND: f64 = (3u64 << 51) as f64;

/// `a * b + c`, in one step where every processor of the kind has one for it.
#[inline(always)]
fn add(a: f64, b: f64, c: f64) -> f64 {
    if cfg!(target_arch = "aarch64") { a.mul_add(b, c) } else { a * b + c }
}

/// The polynomial with these factors, of which the last belongs to the highest power.
#[inline(always)]
fn series<const N: usize>(x: f64, factors: [f64; N]) -> f64 {
    let mut out = factors[N - 1];
    for f in factors[..N - 1].iter().rev() {
        out = add(out, x, *f);
    }
    out
}

/// Some numbers.
type Part = [f64; PART];

/// Replaces numbers by what `quick` makes of them, which also tells whether that is good. If not, `exact` is asked.
#[inline(always)]
fn each(all: &mut [f64], quick: impl Fn(f64) -> (f64, bool), exact: impl Fn(f64) -> f64) {
    let quick = |a: &Part, _: &Part, out: &mut Part, good: &mut [u64; PART]| {
        let mut all = 1;
        for i in 0..PART {
            let (new, fits) = quick(a[i]);
            (out[i], good[i]) = (new, fits as u64);
            all &= fits as u64;
        }
        all == 1
    };
    zip(all, &[], quick, |v, _| exact(v));
}

/// The same for two numbers, of which `quick` gets some at once. It tells which results are good, and whether all are.
#[inline(always)]
fn zip(
    all: &mut [f64],
    by: &[f64],
    quick: impl Fn(&Part, &Part, &mut Part, &mut [u64; PART]) -> bool,
    exact: impl Fn(f64, f64) -> f64,
) {
    let (mut a, mut b, mut out, mut good) = ([0.0; PART], [0.0; PART], [0.0; PART], [0; PART]);
    for (k, part) in all.chunks_mut(PART).enumerate() {
        // The last part has the same steps, so that there is one place for them and the compiler puts them right there.
        a[..part.len()].copy_from_slice(part);
        if let Some(by) = by.get(k * PART..k * PART + part.len()) {
            b[..part.len()].copy_from_slice(by);
        }
        let all_good = quick(&a, &b, &mut out, &mut good);
        part.copy_from_slice(&out[..part.len()]);
        for (i, v) in part.iter_mut().enumerate().filter(|(i, _)| !all_good && good[*i] == 0) {
            *v = exact(a[i], b[i]);
        }
    }
}

const LN2: (f64, f64) = (6.931_471_803_691_238e-1, 1.908_214_929_270_587_7e-10);

/// e to the power of `x + more`, of which `more` is tiny.
#[inline(always)]
fn exp_of(x: f64, more: f64) -> f64 {
    const FACTORS: [f64; 12] = {
        // 1/2!, 1/3!, …
        let (mut out, mut i, mut n) = ([0.0; 12], 0, 1.0);
        while i < 12 {
            n *= (i + 2) as f64;
            out[i] = 1.0 / n;
            i += 1;
        }
        out
    };
    let shifted = add(x, std::f64::consts::LOG2_E, ROUND);
    let n = shifted - ROUND;
    let rest = add(n, -LN2.1, add(n, -LN2.0, x)) + more;
    let power = f64::from_bits(shifted.to_bits().wrapping_add(1023) << 52);
    let grown = add(rest * rest, series(rest, FACTORS), rest);
    add(power, grown, power)
}

pub fn exp(all: &mut [f64]) {
    each(all, |x| (exp_of(x, 0.0), x.abs() <= 708.0 || x.is_nan()), f64::exp);
}

/// Splits a positive number into a power of two and `1 + f`, which is between the roots of 1/2 and 2.
#[inline(always)]
fn split(x: f64) -> (f64, f64) {
    const LEAST: u64 = 0x3fe6_a09e_667f_3bcd;
    let bits = x.to_bits().wrapping_sub(LEAST);
    let power = f64::from_bits(ROUND.to_bits().wrapping_add((bits as i64 >> 52) as u64)) - ROUND;
    (power, f64::from_bits((bits & ((1 << 52) - 1)).wrapping_add(LEAST)) - 1.0)
}

/// What a logarithm is outside of the usual numbers, and whether it needs no special care.
#[inline(always)]
#[expect(clippy::neg_cmp_op_on_partial_ord, reason = "without a number, there is nothing to correct")]
fn checked_ln(x: f64, ln: f64) -> (f64, bool) {
    let special = if x == 0.0 { f64::NEG_INFINITY } else { f64::NAN };
    (if x > 0.0 { ln } else { special }, is_usual(x) || !(x > 0.0))
}

#[inline(always)]
fn is_usual(x: f64) -> bool {
    const LEAST: u64 = f64::MIN_POSITIVE.to_bits();
    x.to_bits().wrapping_sub(LEAST) < f64::INFINITY.to_bits() - LEAST
}

/// `s` and `r` for ln(1 + f) = f - f²/2 + s · (f²/2 + r), as in the C library of Sun.
#[inline(always)]
fn ln_parts(f: f64) -> (f64, f64) {
    let s = f / (2.0 + f);
    let z = s * s;
    let factors = [
        6.666_666_666_666_735e-1,
        3.999_999_999_940_942e-1,
        2.857_142_874_366_239e-1,
        2.222_219_843_214_978_4e-1,
        1.818_357_216_161_805e-1,
        1.531_383_769_920_937_3e-1,
        1.479_819_860_511_658_6e-1,
    ];
    (s, z * series(z, factors))
}

pub fn ln(all: &mut [f64]) {
    let quick = |x: f64| {
        let (n, f) = split(x);
        let (s, r) = ln_parts(f);
        let half = 0.5 * f * f;
        let out = add(n, LN2.0, add(s, half + r, n * LN2.1) - half + f);
        checked_ln(x, out)
    };
    each(all, quick, f64::ln);
}

pub fn log10(all: &mut [f64]) {
    // 1 / ln(10) and log10(2), in two parts each. The first one has few digits.
    const TENTH: (f64, f64) = (4.342_944_818_781_689e-1, 2.508_294_671_164_527_5e-11);
    const TWO: (f64, f64) = (3.010_299_956_636_117_7e-1, 3.694_239_077_158_931e-13);
    let quick = |x: f64| {
        let (n, f) = split(x);
        let (s, r) = ln_parts(f);
        let half = 0.5 * f * f;
        if cfg!(target_arch = "aarch64") {
            // The logarithm is f and some more. Multiplying and adding in one step tells what the product leaves out.
            const TENTH: (f64, f64) = (std::f64::consts::LOG10_E, 1.098_319_650_216_765e-17);
            let more = s.mul_add(half + r, -half);
            let (a, b) = (n * TWO.0, f * TENTH.0);
            let sum = a + b;
            let rest = more.mul_add(TENTH.0, f.mul_add(TENTH.1, f.mul_add(TENTH.0, -b)));
            let out = n.mul_add(TWO.1, (a - sum) + b) + rest + sum;
            return checked_ln(x, out);
        }
        let high = f64::from_bits((f - half).to_bits() & !0xffff_ffff);
        let low = (f - high) - half + s * (half + r);
        let (a, b) = (n * TWO.0, high * TENTH.0);
        let sum = a + b;
        let rest = n * TWO.1 + (low + high) * TENTH.1 + low * TENTH.0;
        let out = rest + ((a - sum) + b) + sum;
        checked_ln(x, out)
    };
    each(all, quick, f64::log10);
}

/// What is left of an angle without quarter turns, in two parts of which the second one is what the first one has no
/// digits for, and the bits of the number of these. The last one is false for angles that need more care.
#[inline(always)]
#[expect(clippy::neg_cmp_op_on_partial_ord, reason = "without a number, there is nothing to correct")]
fn turn(x: f64) -> (f64, f64, u64, bool) {
    let shifted = add(x, std::f64::consts::FRAC_2_PI, ROUND);
    let n = shifted - ROUND;
    let small = !(x.abs() > 1e6);
    if cfg!(target_arch = "aarch64") {
        // A quarter turn in three parts, each with as many digits as there are. The first step leaves no rest.
        const QUARTER: [f64; 3] =
            [std::f64::consts::FRAC_PI_2, 6.123_233_995_736_766e-17, -1.497_384_904_859_169_8e-33];
        let near = (-n).mul_add(QUARTER[0], x);
        let off = n * QUARTER[1];
        let y = near - off;
        let rest = n.mul_add(QUARTER[2], n.mul_add(QUARTER[1], -off));
        return (y, ((near - y) - off) - rest, shifted.to_bits(), small);
    }
    // The first two parts have few digits, so that the products have no rest.
    const QUARTER: [f64; 3] = [1.570_796_326_734_125_6, 6.077_100_506_303_966e-11, 2.022_266_248_795_950_6e-21];
    let near = x - n * QUARTER[0];
    let off = n * QUARTER[1];
    let r = near - off;
    let off = n * QUARTER[2] - ((near - r) - off);
    let y = r - off;
    // Close to a multiple of a quarter turn, its digits do not suffice.
    (y, (r - y) - off, shifted.to_bits(), small && (y.abs() > 1e-13 || n == 0.0 || x.is_nan()))
}

/// The sine after some more quarter turns.
#[inline(always)]
fn wave(x: f64, quarters: u64) -> (f64, bool) {
    let (y, more, n, good) = turn(x);
    let z = y * y;
    let factors = [
        8.333_333_333_322_49e-3,
        -1.984_126_982_985_795e-4,
        2.755_731_370_707_006_8e-6,
        -2.505_076_025_340_686_3e-8,
        1.589_690_995_211_55e-10,
    ];
    let cube = z * y;
    let sin = y - ((z * (0.5 * more - cube * series(z, factors)) - more) - cube * -1.666_666_666_666_663_2e-1);
    let factors = [
        4.166_666_666_666_66e-2,
        -1.388_888_888_887_411e-3,
        2.480_158_728_947_673e-5,
        -2.755_731_435_139_066_3e-7,
        2.087_572_321_298_175e-9,
        -1.135_964_755_778_819_5e-11,
    ];
    let half = 0.5 * z;
    let one = 1.0 - half;
    let cos = one + (((1.0 - one) - half) + (z * (z * series(z, factors)) - y * more));
    let n = n.wrapping_add(quarters);
    let v = if n & 1 == 0 { sin } else { cos };
    (f64::from_bits(v.to_bits() ^ (n & 2) << 62), good)
}

pub fn sin(all: &mut [f64]) {
    each(all, |x| wave(x, 0), f64::sin);
}

pub fn cos(all: &mut [f64]) {
    each(all, |x| wave(x, 1), f64::cos);
}

pub fn tan(all: &mut [f64]) {
    let quick = |x: f64| {
        let (y, more, n, good) = turn(x);
        // As in the Cephes library.
        let z = y * y;
        let above = series(z, [-1.795_652_519_764_848_8e7, 1.153_516_648_385_874_2e6, -1.309_369_391_813_837_4e4]);
        let factors = [
            -5.386_957_559_294_546e7,
            2.500_838_018_233_579e7,
            -1.320_892_344_402_109_7e6,
            1.368_129_634_706_929_6e4,
            1.0,
        ];
        let q = z * above / series(z, factors);
        let small = add(y, q, add(more, z, more));
        let tan = y + small;
        // -1 / (y + small), with what `tan` has no digits for.
        let inverse = -1.0 / tan;
        let turned = add(inverse, add(inverse, tan, 1.0) + inverse * ((y - tan) + small), inverse);
        (if n & 1 == 0 { tan } else { turned }, good)
    };
    each(all, quick, f64::tan);
}

/// The remainder that has the sign of `b`'s size, like `f64::rem_euclid`.
pub fn rem(all: &mut [f64], by: &[f64]) {
    let quick = |a: &Part, b: &Part, out: &mut Part, good: &mut [u64; PART]| {
        let mut all = 1;
        for i in 0..PART {
            let (new, fits) = quick_rem::<{ cfg!(target_arch = "aarch64") }>(a[i], b[i]);
            let empty = a[i].is_nan() | b[i].is_nan();
            (out[i], good[i]) = (if empty { f64::NAN } else { new }, (fits | empty) as u64);
            all &= good[i];
        }
        all == 1
    };
    zip(all, by, quick, f64::rem_euclid);
}

/// `ONCE` is for processors that multiply and add in one step, without rounding in between.
#[inline(always)]
fn quick_rem<const ONCE: bool>(v: f64, by: f64) -> (f64, bool) {
    let (a, b) = (v.abs(), by.abs());
    let times = a / b;
    let near = (times + ROUND) - ROUND;
    let n = if near > times { near - 1.0 } else { near };
    let rest = if ONCE {
        (-n).mul_add(b, a)
    } else {
        // The first half of the digits goes without rounding, and so does the second one.
        let high = f64::from_bits(b.to_bits() & !0x7ff_ffff);
        (a - n * high) - n * (b - high)
    };
    // If the division was rounded up to a whole number.
    let rest = if rest < 0.0 { rest + b } else { rest };
    let rest = f64::from_bits(rest.to_bits() | (v.to_bits() & 1 << 63));
    let most = if ONCE { (1u64 << 51) as f64 } else { (1 << 25) as f64 };
    let good = times < most && (1e-290..f64::INFINITY).contains(&b);
    (if rest < 0.0 { rest + b } else { rest }, good)
}

pub fn pow(all: &mut [f64], by: &[f64]) {
    if by.iter().all(|b| *b == 2.0) {
        return all.iter_mut().for_each(|v| *v *= *v);
    }
    if !cfg!(target_arch = "aarch64") {
        return all.iter_mut().zip(by).for_each(|(v, by)| {
            *v = if v.is_nan() || by.is_nan() { f64::NAN } else { v.powf(*by) };
        });
    }
    // Together, these steps are too many for the compiler to do them for several numbers at once.
    let quick = |a: &Part, b: &Part, out: &mut Part, good: &mut [u64; PART]| {
        let (mut x, mut low) = ([0.0; PART], [0.0; PART]);
        for i in 0..PART {
            (x[i], low[i]) = ln_times(a[i].abs(), b[i]);
        }
        for i in 0..PART {
            out[i] = exp_of(x[i], low[i]);
        }
        let fits = |i: usize| is_usual(a[i].abs()) & (x[i].abs() < 700.0) & (b[i].abs() <= MOST);
        if (0..PART).fold(true, |all, i| all & (a[i] > 0.0) & fits(i)) {
            return true;
        }
        for i in 0..PART {
            let whole = (b[i].abs() + ROUND) - ROUND == b[i].abs();
            let odd = whole & ((b[i].abs() + ROUND).to_bits() & 1 == 1);
            // Some numbers below zero have no power.
            let sign = if odd { -1.0 } else { 1.0 };
            let below = if whole { out[i] * sign } else { f64::NAN };
            let power = if a[i] > 0.0 { out[i] } else { below };
            let empty = a[i].is_nan() | b[i].is_nan();
            let zero = (a[i] == 0.0) & (b[i] > 0.0) & !odd;
            out[i] = if empty { f64::NAN } else { if zero { 0.0 } else { power } };
            good[i] = (empty | zero | fits(i)) as u64;
        }
        false
    };
    zip(all, by, quick, f64::powf);
}

/// Larger exponents need more digits of the logarithm than `ln_times` finds, since they make its error larger.
const MOST: f64 = 4.0;

/// `by * ln(size)` in two parts, for a processor that multiplies and adds in one step.
#[inline(always)]
fn ln_times(size: f64, by: f64) -> (f64, f64) {
    let (n, f) = split(size);
    let (s, r) = ln_parts(f);
    let part = 0.5 * f;
    let half = part * f;
    let ln = f - half;
    let rest = s.mul_add(half + r, ((f - ln) - half) - part.mul_add(f, -half));
    // The power of two on top of it.
    let high = n * LN2.0;
    let all = high + ln;
    let low = n.mul_add(LN2.1, (high - all) + ln + rest);
    let x = by * all;
    (x, by.mul_add(low, by.mul_add(all, -x)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn random() -> impl FnMut() -> u64 {
        let mut seed = 7u64;
        move || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            seed ^ seed >> 29
        }
    }

    /// How many numbers lie between two.
    fn apart(a: f64, b: f64) -> u64 {
        if a == b || a.is_nan() && b.is_nan() {
            return 0;
        }
        let place = |v: f64| if v < 0.0 { -((v.to_bits() & !(1 << 63)) as i64) } else { v.to_bits() as i64 };
        place(a).saturating_sub(place(b)).unsigned_abs()
    }

    #[test]
    fn like_those_of_the_system() {
        type Case = (&'static str, fn(&mut [f64]), fn(f64) -> f64, u64);
        // Some systems are less exact: log10 of Linux and sin of macOS on Intel processors are off by about 2.
        let old_mac = cfg!(all(target_os = "macos", target_arch = "x86_64"));
        let functions: [Case; 6] = [
            ("exp", exp, f64::exp, 1),
            ("ln", ln, f64::ln, 1),
            ("log10", log10, f64::log10, if cfg!(target_os = "linux") { 3 } else { 1 }),
            ("sin", sin, f64::sin, if old_mac { 3 } else { 1 }),
            ("cos", cos, f64::cos, if old_mac { 3 } else { 1 }),
            // Both are off by up to 3.
            ("tan", tan, f64::tan, if old_mac { 6 } else { 4 }),
        ];
        let mut next = random();
        for (name, f, exact, most) in functions {
            let special = [0.0, -0.0, 1.0, -1.0, 1000.0, 1e-300, 1e-320, 1e300, 709.5, -745.0, -750.0, f64::NAN];
            let more = [f64::INFINITY, f64::NEG_INFINITY, std::f64::consts::FRAC_PI_2, std::f64::consts::PI, 1e22];
            let mut all: Vec<f64> = special.into_iter().chain(more).collect();
            for size in [1e-9, 0.1, 2.0, 40.0, 700.0, 1e5, 1e6, 1e9, 1e300] {
                all.extend((0..4000).map(|_| (next() >> 11) as f64 / (1u64 << 52) as f64 * size - size * 0.7));
                all.extend((0..4000).map(|_| next() as f64 / u64::MAX as f64 * size));
            }
            // Multiples of a quarter turn, where little is left, and numbers with few digits.
            all.extend((0..4000).map(|i| i as f64 * std::f64::consts::FRAC_PI_2));
            all.extend((0..4000).map(|i| i as f64 / 100.0));
            let mut out = all.clone();
            f(&mut out);
            for (x, v) in all.iter().zip(&out) {
                assert!(apart(*v, exact(*x)) <= most, "{name}({x}) = {v}, not {}", exact(*x));
                // The numbers around it make no difference.
                let mut one = [*x];
                f(&mut one);
                assert!(apart(one[0], *v) == 0, "{name}({x})");
            }
        }
    }

    #[test]
    fn remainders_are_exact() {
        let mut next = random();
        let special = [0.0, -0.0, 3.0, -3.0, 0.1, 1e-320, 1e300, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, 360.0];
        let mut pairs: Vec<(f64, f64)> = special.iter().flat_map(|a| special.map(|b| (*a, b))).collect();
        for digits in [1.0, 10.0, 1e3, 1e9] {
            pairs.extend((0..30_000).map(|_| {
                let mut one = || (next() >> 44) as f64 / digits - 5e4 / digits;
                (one(), one() / 16.0)
            }));
        }
        pairs.extend((0..100_000).map(|_| (f64::from_bits(next()), f64::from_bits(next()))));
        pairs.extend((1..50_000).map(|i| (i as f64 * 0.1, 0.1)));
        let (mut a, b): (Vec<f64>, Vec<f64>) = pairs.iter().copied().unzip();
        rem(&mut a, &b);
        for ((x, y), v) in pairs.iter().zip(a) {
            let want = if x.is_nan() || y.is_nan() { f64::NAN } else { x.rem_euclid(*y) };
            assert!(apart(v, want) == 0, "{x} % {y} = {v}, not {want}");
            for (v, good) in [quick_rem::<false>(*x, *y), quick_rem::<true>(*x, *y)] {
                assert!(!good || x.is_nan() || y.is_nan() || apart(v, want) == 0, "{x} % {y} = {v}, not {want}");
            }
        }
    }

    #[test]
    fn powers() {
        let mut next = random();
        let special = [0.0, -0.0, 1.0, -1.0, 2.0, -2.0, 0.5, -3.0, 1e-320, 1e300, f64::INFINITY, f64::NAN, 1e16];
        let mut pairs: Vec<(f64, f64)> = special.iter().flat_map(|a| special.map(|b| (*a, b))).collect();
        for (size, by) in [(2.0, 3.0), (100.0, 10.0), (1e5, 60.0), (1e-3, 100.0), (1.01, 40_000.0)] {
            pairs.extend((0..20_000).map(|i| {
                let mut one = || next() as f64 / u64::MAX as f64;
                let by = one() * by - by / 3.0;
                (one() * size, if i % 3 == 0 { by.round() } else { by })
            }));
        }
        pairs.extend((0..3000).map(|i| (i as f64 / 10.0 - 150.0, 3.0)));
        for (a, b) in [(1.5, 0.5), (10.0, 5.0), (-7.0, 3.0), (-7.0, 4.0), (-7.0, 0.5), (3.0, 2.0)] {
            pairs.push((a, b));
        }
        let (mut a, b): (Vec<f64>, Vec<f64>) = pairs.iter().copied().unzip();
        pow(&mut a, &b);
        for ((x, y), v) in pairs.iter().zip(a) {
            let want = if x.is_nan() || y.is_nan() { f64::NAN } else { x.powf(*y) };
            assert!(apart(v, want) <= 1, "{x} ^ {y} = {v}, not {want}");
        }
    }
}
