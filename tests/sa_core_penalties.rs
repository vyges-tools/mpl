// SPDX-License-Identifier: Apache-2.0
//! Ports of upstream's `TestSACorePenalties` gtest suite (OpenROAD #12139 and #12447, in the
//! b6cfa691 pin): the hard core's cost and weight contracts, through construction, a weight reset,
//! the cost read and `initialize`.
//!
//! ℹ️ Same fixture as upstream's: two 20000 x 20000 hard macros in a 100000 x 100000 outline at
//! 1000 units per micron, four equal action probabilities, ten perturbations, seed 42. Like the
//! originals these assert contracts, not golden numbers.

use vyges_mpl::anneal::{
    init_sequence_pair, ActionProbabilities, Normalization, Penalties, SaParameters, Search,
    ShapeCurve, SoftMacro, SoftWeights,
};
use vyges_mpl::placement::HardActionProbabilities;
use vyges_mpl::rng::Mt19937;

const OUTLINE: i32 = 100_000;
const MACRO: i32 = 20_000;

/// Five-term weights as the hard core takes them; the soft-only four stay zero.
fn core_weights(area: f32, outline: f32, wirelength: f32, guidance: f32, fence: f32) -> SoftWeights {
    SoftWeights {
        area,
        outline,
        wirelength,
        guidance,
        fence,
        boundary: 0.0,
        soft_blockage: 0.0,
        fixed_macros: 0.0,
        notch: 0.0,
    }
}

fn make_core(weights: SoftWeights) -> Search {
    let hard = SoftMacro {
        x: 0,
        y: 0,
        width: MACRO,
        height: MACRO,
        fixed: false,
        area: MACRO as i64 * MACRO as i64,
        is_macro_cluster: false,
    };
    Search {
        macros: vec![hard; 2],
        curves: vec![ShapeCurve::default(); 2],
        sp: init_sequence_pair(2),
        width: 0,
        height: 0,
        penalties: Penalties::default(),
        placement: None,
        outline_width: OUTLINE,
        outline_height: OUTLINE,
        dbu_per_micron: 1000,
        fixed_bboxes: Vec::new(),
        weights,
        normalization: Normalization::default(),
        probabilities: ActionProbabilities::normalized(0.25, 0.25, 0.25, 0.25, 0.0),
        action: None,
        hard_probabilities: Some(HardActionProbabilities {
            pos_swap: 0.25,
            neg_swap: 0.25,
            double_swap: 0.25,
            exchange: 0.25,
        }),
        cost_history: Vec::new(),
    }
}

fn initialize(core: &mut Search) {
    let params = SaParameters {
        init_prob: 0.1,
        max_num_step: 1,
        num_perturb_per_step: 10,
        ..SaParameters::default()
    };
    core.initialize(&mut Mt19937::new(42), &params);
}

/// Upstream `ConstructorStoresAllMacros`.
#[test]
fn the_core_keeps_every_macro_it_is_built_with() {
    assert_eq!(make_core(core_weights(0.0, 0.0, 0.0, 0.0, 0.0)).macros.len(), 2);
}

/// Upstream `AllZeroWeightsYieldZeroCost`: with every weight zero there is nothing to add.
#[test]
fn all_zero_weights_yield_zero_cost() {
    let mut core = make_core(core_weights(0.0, 0.0, 0.0, 0.0, 0.0));
    initialize(&mut core);
    assert_eq!(core.norm_cost(), 0.0);
}

/// Upstream `ReapplyingSameWeightsLeavesCostUnchanged`: resetting the weights to the values the
/// core was built with must not move the cost it already reported.
#[test]
fn reapplying_the_same_weights_leaves_the_cost_unchanged() {
    let weights = core_weights(1.0, 1.0, 1.0, 1.0, 1.0);
    let mut core = make_core(weights);
    initialize(&mut core);
    let before = core.norm_cost();
    core.weights = weights;
    assert_eq!(core.norm_cost(), before);
}

/// Upstream `GivingAZeroedWeightAPositiveValueMovesCostOffZero`: area is never weight-gated when it
/// is computed, and two placed macros always have a non-zero bounding box.
#[test]
fn giving_the_area_weight_a_value_moves_the_cost_off_zero() {
    let mut core = make_core(core_weights(0.0, 0.0, 0.0, 0.0, 0.0));
    initialize(&mut core);
    assert_eq!(core.norm_cost(), 0.0);
    core.weights = core_weights(1.0, 0.0, 0.0, 0.0, 0.0);
    assert!(core.norm_cost() > 0.0);
}

/// Upstream `AreaTermIsNormalizedByItsAverage` — 🔑 **the witness for the area normalisation.**
/// The two macros pack side by side or stacked, so the bounding box is 40000 x 20000 in every
/// sample and the area ratio is 0.08 throughout. The factor is then the value, and the area term
/// equals its weight. Before OpenROAD #12139 the term entered undivided and this read `0.08`.
#[test]
fn the_area_term_is_normalised_by_its_average() {
    let mut core = make_core(core_weights(1.0, 0.0, 0.0, 0.0, 0.0));
    initialize(&mut core);
    let cost = core.norm_cost();
    // ⚠️ The factor is an f32 mean of ten samples, so it may sit an ulp from the value; upstream
    // compares within four ulps.
    let ulps = (cost.to_bits() as i64 - 1.0f32.to_bits() as i64).abs();
    assert!(ulps <= 4, "cost {cost} is {ulps} ulps from 1.0");
}

/// Upstream `OutlineTermZeroAverageFloorsToOneInsteadOfNaN`: the macros always fit, so every
/// outline sample is exactly zero. Without the `<= 1e-4 -> 1.0` floor the term would be `0 / 0`
/// and poison the whole cost — and since #12139 there is no per-term gate to catch it.
#[test]
fn a_zero_outline_average_floors_to_one_instead_of_nan() {
    let mut core = make_core(core_weights(0.0, 1.0, 0.0, 0.0, 0.0));
    initialize(&mut core);
    assert_eq!(core.normalization.outline, 1.0);
    assert_eq!(core.norm_cost(), 0.0);
}

/// Upstream `FitsWithinItsOwnReportedDimensions`.
#[test]
fn the_core_fits_within_its_own_reported_dimensions() {
    let mut core = make_core(core_weights(1.0, 0.0, 0.0, 0.0, 0.0));
    initialize(&mut core);
    core.outline_width = core.width;
    core.outline_height = core.height;
    assert!(core.fits_in_outline());
}
