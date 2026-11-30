#ifndef EQUITY_C11_H
#define EQUITY_C11_H

#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

#if defined(_WIN32)
  #if defined(POKER_C11_BUILD_DLL)
    #define EQ_API __declspec(dllexport)
  #elif defined(POKER_C11_STATIC)
    #define EQ_API
  #else
    #define EQ_API __declspec(dllimport)
  #endif
#else
  #if defined(__GNUC__) || defined(__clang__)
    #define EQ_API __attribute__((visibility("default")))
  #else
    #define EQ_API
  #endif
#endif

/* ============================================================================
 * Card encodings (strictly separated to avoid cross-module confusion):
 *   W7  encoding (w7-equity.mjs): card = rank + 13 * suit  (rank 0..12=2..A, suit 0..3=cdhs)
 *   R4S encoding (ranges-v5.mjs / eval7.mjs / poker.mjs): card = (rank << 2) | suit
 * ============================================================================ */

typedef struct {
    int64_t n;
    int64_t win;
    int64_t tie;
    int64_t lose;
    double equity;
} EqResult;

#define EQ_NUM_COMBOS 1326

typedef struct {
    int32_t n_live;
    int32_t live[EQ_NUM_COMBOS];   /* indices 0..1325 of live combos in lexicographic (a<b) order */
    float   pct[EQ_NUM_COMBOS];    /* strength percentile in [0,1], or -1.0f for dead combos */
    uint8_t flags[EQ_NUM_COMBOS];  /* bit 1: strong draw (FD or OESD/2+ straight outs), bit 2: gutshot, bit 4: nut FD */
} EqBoardInfo;

/* Optional explicit one-time table init (also called automatically lazily, thread-safe). */
EQ_API void eq_init_tables(void);

/* ---- W7 encoding (card = rank + 13 * suit) ---- */

/* Exact 32-bit score identical to w7-equity.mjs eval7ids(c):
 *   bits 24..27: category (0..8)
 *   bits 20..4:  4-bit rank values (2..14) */
EQ_API uint32_t eq_eval7_w7(const uint8_t cards[7]);

/* Batch evaluate n 7-card hands (cards7 has 7*n bytes). */
EQ_API void eq_eval7_w7_batch(const uint8_t *cards7, int32_t n, uint32_t *out_scores);

/* Exact remaining-board HU equity for board_len in {0, 3, 4, 5}.
 * Returns 0 on success, negative on invalid arguments. */
EQ_API int eq_equity_exact_w7(uint8_t h1a, uint8_t h1b,
                              uint8_t h2a, uint8_t h2b,
                              const uint8_t *board, int32_t board_len,
                              EqResult *out);

/* Deterministic Monte Carlo HU equity matching w7-equity.mjs equityMC (same mulberry32 + shuffle). */
EQ_API int eq_equity_mc_w7(uint8_t h1a, uint8_t h1b,
                           uint8_t h2a, uint8_t h2b,
                           const uint8_t *board, int32_t board_len,
                           int32_t iters, uint32_t seed,
                           EqResult *out);

/* Ultra-fast multiway NLH All-in EV over side-pot layers (2..=10 alive players, W7 encoding).
 * - need == 0, 1, 2 (river/turn/flop): exact incremental enumeration over remaining deck.
 * - need >= 3 (preflop 3+ way): deterministic SplitMix64 + Lemire fast-range MC (`mc_iters`).
 * Returns 0 on success, negative on invalid arguments. */
EQ_API int eq_multiway_eval_w7(int32_t n_alive,
                               const uint8_t *holes_w7,
                               const uint8_t *deck_w7, int32_t deck_len,
                               const uint8_t *known_w7, int32_t known_len,
                               int32_t n_layers,
                               const uint16_t *layer_masks,
                               const double *layer_net,
                               int32_t mc_iters,
                               uint64_t seed,
                               double *out_payouts);

/* ---- R4S encoding (card = (rank << 2) | suit) ---- */

/* Fast 5..7-card evaluator in R4S encoding (same strength ordering as poker.mjs score() / eval7.mjs). */
EQ_API uint32_t eq_eval_r4s(const uint8_t *cards, int32_t n);

/* Compute full boardInfo (live combos, percentiles, draw flags) matching ranges-v5.mjs boardInfo().
 * board_len in {3, 4, 5}. */
EQ_API int eq_board_info_r4s(const uint8_t *board, int32_t board_len, EqBoardInfo *out);

/* Compute heroEquity(boardIds, ha, hb, wCombo) matching ranges-v5.mjs heroEquity().
 * Note: stateless deterministic hash of the exact input board order (unlike ranges-v5.mjs,
 * which shares a cached runoutTable across permutations of the same flop). Pass boards in
 * canonical order (e.g. sorted flop) if permutation invariance is desired. */
EQ_API double eq_hero_equity_r4s(const uint8_t *board, int32_t board_len,
                                 uint8_t ha, uint8_t hb,
                                 const double w_combo[EQ_NUM_COMBOS]);

#ifdef __cplusplus
}
#endif

#endif /* EQUITY_C11_H */
