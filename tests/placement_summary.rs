// SPDX-License-Identifier: Apache-2.0
//! The `Cluster Placement Summary` table, byte for byte.

use vyges_mpl::anneal::{Normalization, Penalties, SoftWeights};
use vyges_mpl::placement::cluster_placement_summary;

/// 🔑 **Byte for byte, including the trailing space on every row and the blank line before the
/// header.** Both are in upstream's format strings, and a harness diffing this text sees them.
#[test]
fn the_table_matches_upstreams_format_exactly() {
    let weights = SoftWeights {
        area: 0.1,
        outline: 100.0,
        wirelength: 100.0,
        guidance: 10.0,
        fence: 10.0,
        boundary: 50.0,
        soft_blockage: 50.0,
        fixed_macros: 100.0,
        notch: 50.0,
    };
    let penalties = Penalties { outline: 0.5, wirelength: 0.25, ..Default::default() };
    let norms = Normalization { area: 0.5, outline: 2.0, wirelength: 0.5, ..Default::default() };

    let got = cluster_placement_summary(
        0,
        (0, 0, 440_040, 442_400),
        &penalties,
        &weights,
        &norms,
        0.75,
        12.5,
        2000,
    );

    let expected = "\
Id: 0
Outline: (  0.00     0.00  ) ( 220.02   221.20 )

  Penalty Type  |  Weight  |  Value  |  Norm. Factor  |  Cost
---------------------------------------------------------------
           Area |   0.1000 |  0.7500 |         0.5000 |  0.1500 
        Outline | 100.0000 |  0.5000 |         2.0000 | 25.0000 
    Wire Length | 100.0000 |  0.2500 |         0.5000 | 50.0000 
       Guidance |  10.0000 |  0.0000 |         1.0000 |  0.0000 
          Fence |  10.0000 |  0.0000 |         1.0000 |  0.0000 
       Boundary |  50.0000 |  0.0000 |         1.0000 |  0.0000 
  Soft Blockage |  50.0000 |  0.0000 |         1.0000 |  0.0000 
   Fixed Macros | 100.0000 |  0.0000 |         1.0000 |  0.0000 
          Notch |  50.0000 |  0.0000 |         1.0000 |  0.0000 
---------------------------------------------------------------
  Total Cost                                            12.5000 

";
    assert_eq!(got, expected, "\n--- got ---\n{got}");
}

/// ⚠️ **The outline is CENTRED in eight columns**, which is why a two-digit and a three-digit
/// coordinate line up differently — the reference's own capture shows exactly this spacing.
#[test]
fn the_outline_coordinates_are_centred_in_eight_columns() {
    let got = cluster_placement_summary(
        7,
        (0, 0, 440_040, 442_400),
        &Penalties::default(),
        &SoftWeights::placement_defaults(),
        &Normalization::default(),
        0.0,
        0.0,
        2000,
    );
    assert!(
        got.contains("Outline: (  0.00     0.00  ) ( 220.02   221.20 )\n"),
        "\n{got}"
    );
    assert!(got.starts_with("Id: 7\n"));
}

/// ⛔ **The Area row prints the MEASURED factor** (OpenROAD #12139, in the b6cfa691 pin). The
/// table walks the core's penalty list and area is on it with the factor that divides it in the
/// cost. Before that pin the row printed a literal `1.0` whatever had been measured.
#[test]
fn the_area_factor_is_the_measured_one() {
    let table = |area_norm: f32| {
        cluster_placement_summary(
            0,
            (0, 0, 2000, 2000),
            &Penalties::default(),
            &SoftWeights::placement_defaults(),
            &Normalization { area: area_norm, ..Default::default() },
            0.5,
            0.0,
            2000,
        )
    };
    assert_ne!(table(1.0), table(0.25), "the measured factor reaches the table");
    assert!(table(0.25).contains("Area |   0.1000 |  0.5000 |         0.2500 |  0.2000 \n"));
}

/// ⛔ **NINE rows, `Fixed Macros` between `Soft Blockage` and `Notch`** (OpenROAD #12139). The
/// list order is the cost's order; before that pin the term was summed but not printed.
#[test]
fn the_fixed_macros_row_sits_between_soft_blockage_and_notch() {
    let got = cluster_placement_summary(
        0,
        (0, 0, 2000, 2000),
        &Penalties { fixed_macros: 99.0, ..Default::default() },
        &SoftWeights::placement_defaults(),
        &Normalization::default(),
        0.0,
        0.0,
        2000,
    );
    // ⚠️ The HEADER also contains " | ", so it has to be excluded.
    let rows: Vec<&str> =
        got.lines().filter(|l| l.contains(" | ") && !l.contains("Penalty Type")).collect();
    assert_eq!(rows.len(), 9, "nine rows, nine terms: \n{got}");
    assert!(rows[6].starts_with("  Soft Blockage |"), "{}", rows[6]);
    assert_eq!(rows[7], "   Fixed Macros | 100.0000 | 99.0000 |         1.0000 | 9900.0000 ");
    assert!(rows[8].starts_with("          Notch |"), "{}", rows[8]);
}

/// ⛔ **The Cost column is RECOMPUTED** as `weight * value / factor`, not taken from the cost
/// function — so the table prints whatever the caller passes as the total.
/// ℹ️ A zero factor is unreachable: `initialize` floors every factor at or below `1e-4` to `1.0`.
#[test]
fn the_cost_column_is_recomputed_and_can_diverge_from_the_total() {
    let got = cluster_placement_summary(
        0,
        (0, 0, 2000, 2000),
        &Penalties { outline: 1.0, ..Default::default() },
        &SoftWeights::placement_defaults(),
        &Normalization { outline: 0.0, ..Default::default() },
        0.0,
        // A total that disagrees with the rows, to show the column is not read from it.
        0.0,
        2000,
    );
    assert!(got.contains("inf"), "the column prints an infinity: \n{got}");
    assert!(got.contains("  Total Cost                                             0.0000 \n"));
}

/// ⛔ **The MACRO summary has FIVE rows, not nine.** `SACoreHardMacro` derives from the base core
/// only: boundary, soft blockage and notch are `SACoreSoftMacro`'s own members, so the hard core
/// has no such terms rather than weighting them zero.
///
/// 🔑 The layout is the reference's own, from `hmplogs/fixed_macros1.log` — the header, the
/// rules, the column alignment and the two trailing spaces are all upstream's. The Area factor is
/// the measured one since OpenROAD #12139.
#[test]
fn the_macro_summary_is_the_references_five_row_table() {
    use vyges_mpl::placement::macro_placement_summary;
    let got = macro_placement_summary(
        2,
        (0, 0, 200_000, 200_280),
        &Penalties::default(),
        &SoftWeights::placement_defaults(),
        &Normalization { area: 0.5, ..Default::default() },
        1.0,
        0.1,
        2000,
    );
    let want = "\
Id: 2
Outline: (  0.00     0.00  ) ( 100.00   100.14 )

  Penalty Type  |  Weight  |  Value  |  Norm. Factor  |  Cost
---------------------------------------------------------------
           Area |   0.1000 |  1.0000 |         0.5000 |  0.2000 
        Outline | 100.0000 |  0.0000 |         1.0000 |  0.0000 
    Wire Length | 100.0000 |  0.0000 |         1.0000 |  0.0000 
       Guidance |  10.0000 |  0.0000 |         1.0000 |  0.0000 
          Fence |  10.0000 |  0.0000 |         1.0000 |  0.0000 
---------------------------------------------------------------
  Total Cost                                             0.1000 

";
    assert_eq!(got, want);
}
