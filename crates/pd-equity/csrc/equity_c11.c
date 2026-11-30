#include "equity_c11.h"

#include <stdlib.h>
#include <string.h>
#include <stdatomic.h>

#if defined(__GNUC__) || defined(__clang__)
  #define EQ_CLZ32(x)    __builtin_clz(x)
  #define EQ_CTZ32(x)    __builtin_ctz(x)
  #define EQ_POPCNT32(x) __builtin_popcount(x)
  #define EQ_LIKELY(x)   __builtin_expect(!!(x), 1)
  #define EQ_UNLIKELY(x) __builtin_expect(!!(x), 0)
#else
  static inline int eq_clz32_fb(uint32_t x) {
      int n = 0;
      for (int b = 31; b >= 0; --b) { if (x & (1u << b)) return n; n++; }
      return 32;
  }
  static inline int eq_ctz32_fb(uint32_t x) {
      int n = 0;
      for (int b = 0; b < 32; ++b) { if (x & (1u << b)) return n; n++; }
      return 32;
  }
  static inline int eq_popcnt32_fb(uint32_t x) {
      int c = 0; while (x) { x &= x - 1; c++; } return c;
  }
  #define EQ_CLZ32(x)    eq_clz32_fb(x)
  #define EQ_CTZ32(x)    eq_ctz32_fb(x)
  #define EQ_POPCNT32(x) eq_popcnt32_fb(x)
  #define EQ_LIKELY(x)   (x)
  #define EQ_UNLIKELY(x) (x)
#endif

/* ============================================================================
 * L1-resident lookup tables (8192 entries for 13-bit rank masks)
 * ============================================================================ */

static int8_t   g_straight_hi[8192];     /* high rank 3..12, or -1 */
static uint32_t g_flush_score[8192];     /* cat=8 (SF) or cat=5 (Flush) score in w7 format */
static uint32_t g_top5_score[8192];      /* cat=0 (High Card) top-5 nibbles in w7 format */
static uint32_t g_top3_shift8[8192];     /* top-3 nibbles shifted to bits 16,12,8 (for Pair kickers) */
static uint32_t g_top2_shift12[8192];    /* top-2 nibbles shifted to bits 16,12 (for Trips kickers) */
static uint8_t  g_str_draw_flag[8192];   /* 0=none, 1=2+ outs (strong), 2=1 out (gutshot) */

/* Precomputed card tables for both encodings */
static uint8_t  g_w7_rank[52], g_w7_suit[52];
static uint16_t g_w7_rbit[52];
static uint32_t g_w7_sadd[52];

/* Combo table matching ranges-v5.mjs: for a=0..51, for b=a+1..51 (R4S encoding) */
static uint8_t g_combo_a[EQ_NUM_COMBOS];
static uint8_t g_combo_b[EQ_NUM_COMBOS];

static atomic_int g_tables_ready = 0;

static int8_t calc_straight_hi(uint32_t mask) {
    for (int hi = 12; hi >= 4; --hi) {
        uint32_t need = 0x1fu << (hi - 4);
        if ((mask & need) == need) return (int8_t)hi;
    }
    if ((mask & 0x100fu) == 0x100fu) return 3; /* A2345 wheel */
    return -1;
}

static uint32_t pack_top_nibbles(uint32_t mask, int count, int start_shift) {
    uint32_t res = 0;
    int k = 0;
    for (int r = 12; r >= 0 && k < count; --r) {
        if (mask & (1u << r)) {
            res |= (uint32_t)(r + 2) << (start_shift - k * 4);
            k++;
        }
    }
    return res;
}

void eq_init_tables(void) {
    if (atomic_load_explicit(&g_tables_ready, memory_order_acquire) == 2) return;
    int expected = 0;
    if (!atomic_compare_exchange_strong(&g_tables_ready, &expected, 1)) {
        while (atomic_load_explicit(&g_tables_ready, memory_order_acquire) != 2) {
            /* brief spin during one-time ~50 us init */
        }
        return;
    }

    for (uint32_t m = 0; m < 8192; ++m) {
        int8_t sh = calc_straight_hi(m);
        g_straight_hi[m] = sh;
        uint32_t top5 = pack_top_nibbles(m, 5, 20);
        g_top5_score[m] = top5;
        g_flush_score[m] = (sh >= 0)
            ? ((8u << 24) | ((uint32_t)(sh + 2) << 20))
            : ((5u << 24) | top5);
        g_top3_shift8[m]  = pack_top_nibbles(m, 3, 16);
        g_top2_shift12[m] = pack_top_nibbles(m, 2, 16);

        if (sh >= 0) {
            g_str_draw_flag[m] = 0;
        } else {
            int outs = 0;
            for (int r = 0; r < 13; ++r) {
                if (!(m & (1u << r)) && calc_straight_hi(m | (1u << r)) >= 0) outs++;
            }
            g_str_draw_flag[m] = (outs >= 2) ? 1u : (outs == 1 ? 2u : 0u);
        }
    }

    for (int c = 0; c < 52; ++c) {
        int r = c % 13;
        int s = c / 13;
        g_w7_rank[c] = (uint8_t)r;
        g_w7_suit[c] = (uint8_t)s;
        g_w7_rbit[c] = (uint16_t)(1u << r);
        g_w7_sadd[c] = 1u << (s * 8);
    }

    int idx = 0;
    for (int a = 0; a < 52; ++a) {
        for (int b = a + 1; b < 52; ++b) {
            g_combo_a[idx] = (uint8_t)a;
            g_combo_b[idx] = (uint8_t)b;
            idx++;
        }
    }

    atomic_store_explicit(&g_tables_ready, 2, memory_order_release);
}

/* ============================================================================
 * Core bitmask 5..7-card evaluator (produces exact w7-equity.mjs 32-bit score)
 * ============================================================================ */

static inline uint32_t eval_from_masks(uint32_t m1, uint32_t m2, uint32_t m3, uint32_t m4,
                                       uint32_t suit_cnt, const uint16_t sm[4]) {
    /* Packed byte check: any suit byte >= 5 iff ((suit_cnt + 0x03030303u) & 0x08080808u) != 0 */
    uint32_t flush_flag = (suit_cnt + 0x03030303u) & 0x08080808u;
    int flush_suit = -1;
    if (EQ_UNLIKELY(flush_flag != 0)) {
        flush_suit = EQ_CTZ32(flush_flag) >> 3;
        uint32_t fs = g_flush_score[sm[flush_suit]];
        if (EQ_UNLIKELY((fs >> 24) == 8u)) return fs; /* Straight Flush */
    }

    if (EQ_UNLIKELY(m4 != 0)) {
        uint32_t q = 31u - (uint32_t)EQ_CLZ32(m4);
        uint32_t rem = m1 ^ m4;
        uint32_t k = rem ? (31u - (uint32_t)EQ_CLZ32(rem) + 2u) : 0u;
        return (7u << 24) | ((q + 2u) << 20) | (k << 16);
    }

    if (EQ_UNLIKELY(m3 != 0)) {
        uint32_t t1 = 31u - (uint32_t)EQ_CLZ32(m3);
        uint32_t rem_p = m2 ^ (1u << t1);
        if (rem_p != 0) {
            uint32_t pair = 31u - (uint32_t)EQ_CLZ32(rem_p);
            return (6u << 24) | ((t1 + 2u) << 20) | ((pair + 2u) << 16);
        }
        if (EQ_UNLIKELY(flush_suit >= 0)) return g_flush_score[sm[flush_suit]];
        int8_t sh = g_straight_hi[m1];
        if (EQ_UNLIKELY(sh >= 0)) return (4u << 24) | ((uint32_t)(sh + 2) << 20);
        return (3u << 24) | ((t1 + 2u) << 20) | g_top2_shift12[m1 ^ m3];
    }

    if (EQ_UNLIKELY(flush_suit >= 0)) {
        return g_flush_score[sm[flush_suit]];
    }

    int8_t sh = g_straight_hi[m1];
    if (EQ_UNLIKELY(sh >= 0)) {
        return (4u << 24) | ((uint32_t)(sh + 2) << 20);
    }

    if (m2 != 0) {
        uint32_t p1 = 31u - (uint32_t)EQ_CLZ32(m2);
        uint32_t m2_rem = m2 ^ (1u << p1);
        if (m2_rem != 0) {
            uint32_t p2 = 31u - (uint32_t)EQ_CLZ32(m2_rem);
            uint32_t k_mask = m1 ^ ((1u << p1) | (1u << p2));
            uint32_t k = k_mask ? (31u - (uint32_t)EQ_CLZ32(k_mask) + 2u) : 0u;
            return (2u << 24) | ((p1 + 2u) << 20) | ((p2 + 2u) << 16) | (k << 12);
        }
        return (1u << 24) | ((p1 + 2u) << 20) | g_top3_shift8[m1 ^ m2];
    }

    return g_top5_score[m1];
}

static inline uint32_t eval7_w7_inline(const uint8_t c[7]) {
    uint32_t m1 = 0, m2 = 0, m3 = 0, m4 = 0, sc = 0;
    uint16_t sm[4] = {0, 0, 0, 0};
    for (int i = 0; i < 7; ++i) {
        uint8_t x = c[i];
        uint32_t bit = g_w7_rbit[x];
        m4 |= m3 & bit;
        m3 |= m2 & bit;
        m2 |= m1 & bit;
        m1 |= bit;
        sm[g_w7_suit[x]] |= (uint16_t)bit;
        sc += g_w7_sadd[x];
    }
    return eval_from_masks(m1, m2, m3, m4, sc, sm);
}

uint32_t eq_eval7_w7(const uint8_t cards[7]) {
    if (!cards) return 0u;
    for (int i = 0; i < 7; ++i) if (EQ_UNLIKELY(cards[i] >= 52u)) return 0u;
    if (EQ_UNLIKELY(atomic_load_explicit(&g_tables_ready, memory_order_acquire) != 2)) eq_init_tables();
    return eval7_w7_inline(cards);
}

void eq_eval7_w7_batch(const uint8_t *cards7, int32_t n, uint32_t *out_scores) {
    if (!cards7 || !out_scores || n <= 0) return;
    if (EQ_UNLIKELY(atomic_load_explicit(&g_tables_ready, memory_order_acquire) != 2)) eq_init_tables();
    for (int32_t i = 0; i < n; ++i) {
        const uint8_t *c = cards7 + (size_t)i * 7;
        if (EQ_UNLIKELY(c[0] >= 52u || c[1] >= 52u || c[2] >= 52u || c[3] >= 52u ||
                        c[4] >= 52u || c[5] >= 52u || c[6] >= 52u)) {
            out_scores[i] = 0u;
        } else {
            out_scores[i] = eval7_w7_inline(c);
        }
    }
}

/* ============================================================================
 * Incremental mask state for ultra-fast equity_exact (flop / preflop C(48,5))
 * ============================================================================ */

typedef struct {
    uint32_t m1, m2, m3, m4, sc;
    uint16_t sm[4];
} HandState;

static inline void state_init(HandState *st) {
    st->m1 = st->m2 = st->m3 = st->m4 = st->sc = 0;
    st->sm[0] = st->sm[1] = st->sm[2] = st->sm[3] = 0;
}

static inline void state_add_w7(HandState *st, uint8_t x) {
    uint32_t bit = g_w7_rbit[x];
    st->m4 |= st->m3 & bit;
    st->m3 |= st->m2 & bit;
    st->m2 |= st->m1 & bit;
    st->m1 |= bit;
    st->sm[g_w7_suit[x]] |= (uint16_t)bit;
    st->sc += g_w7_sadd[x];
}

static inline uint32_t state_eval(const HandState *st) {
    return eval_from_masks(st->m1, st->m2, st->m3, st->m4, st->sc, st->sm);
}

/* Merge 2-card hole state with 5-card board state (each card disjoint, so no rank exceeds 4). */
static inline uint32_t eval_board_plus_hole(const HandState *b, uint8_t ca, uint8_t cb) {
    uint32_t m1 = b->m1, m2 = b->m2, m3 = b->m3, m4 = b->m4, sc = b->sc;
    uint16_t sm[4] = { b->sm[0], b->sm[1], b->sm[2], b->sm[3] };

    uint32_t ba = g_w7_rbit[ca];
    m4 |= m3 & ba; m3 |= m2 & ba; m2 |= m1 & ba; m1 |= ba;
    sm[g_w7_suit[ca]] |= (uint16_t)ba;
    sc += g_w7_sadd[ca];

    uint32_t bb = g_w7_rbit[cb];
    m4 |= m3 & bb; m3 |= m2 & bb; m2 |= m1 & bb; m1 |= bb;
    sm[g_w7_suit[cb]] |= (uint16_t)bb;
    sc += g_w7_sadd[cb];

    return eval_from_masks(m1, m2, m3, m4, sc, sm);
}

static int build_deck_minus_w7(uint8_t h1a, uint8_t h1b, uint8_t h2a, uint8_t h2b,
                               const uint8_t *board, int32_t board_len,
                               uint8_t deck[52]) {
    uint8_t used[52] = {0};
    if (h1a >= 52 || h1b >= 52 || h2a >= 52 || h2b >= 52) return -1;
    used[h1a] = used[h1b] = used[h2a] = used[h2b] = 1;
    for (int32_t i = 0; i < board_len; ++i) {
        if (board[i] >= 52) return -1;
        used[board[i]] = 1;
    }
    int n = 0;
    for (int c = 0; c < 52; ++c) {
        if (!used[c]) deck[n++] = (uint8_t)c;
    }
    return n;
}

int eq_equity_exact_w7(uint8_t h1a, uint8_t h1b, uint8_t h2a, uint8_t h2b,
                       const uint8_t *board, int32_t board_len, EqResult *out) {
    if (!out || (board_len > 0 && !board)) return -1;
    if (board_len != 0 && board_len != 3 && board_len != 4 && board_len != 5) return -2;
    if (EQ_UNLIKELY(atomic_load_explicit(&g_tables_ready, memory_order_acquire) != 2)) eq_init_tables();

    uint8_t deck[52];
    int D = build_deck_minus_w7(h1a, h1b, h2a, h2b, board, board_len, deck);
    if (D < 0) return -1;

    int64_t win = 0, tie = 0, n = 0;

    if (board_len == 5) {
        HandState b; state_init(&b);
        for (int i = 0; i < 5; ++i) state_add_w7(&b, board[i]);
        uint32_t a = eval_board_plus_hole(&b, h1a, h1b);
        uint32_t c = eval_board_plus_hole(&b, h2a, h2b);
        n = 1;
        if (a > c) win = 1; else if (a == c) tie = 1;
    } else if (board_len == 4) {
        HandState s1, s2;
        state_init(&s1); state_add_w7(&s1, h1a); state_add_w7(&s1, h1b);
        state_init(&s2); state_add_w7(&s2, h2a); state_add_w7(&s2, h2b);
        for (int i = 0; i < 4; ++i) { state_add_w7(&s1, board[i]); state_add_w7(&s2, board[i]); }
        for (int i = 0; i < D; ++i) {
            HandState a = s1, b = s2;
            state_add_w7(&a, deck[i]);
            state_add_w7(&b, deck[i]);
            uint32_t va = state_eval(&a), vb = state_eval(&b);
            n++;
            if (va > vb) win++; else if (va == vb) tie++;
        }
    } else if (board_len == 3) {
        HandState s1, s2;
        state_init(&s1); state_add_w7(&s1, h1a); state_add_w7(&s1, h1b);
        state_init(&s2); state_add_w7(&s2, h2a); state_add_w7(&s2, h2b);
        for (int i = 0; i < 3; ++i) { state_add_w7(&s1, board[i]); state_add_w7(&s2, board[i]); }
        for (int i = 0; i < D; ++i) {
            HandState s1i = s1, s2i = s2;
            state_add_w7(&s1i, deck[i]);
            state_add_w7(&s2i, deck[i]);
            for (int j = i + 1; j < D; ++j) {
                HandState a = s1i, b = s2i;
                state_add_w7(&a, deck[j]);
                state_add_w7(&b, deck[j]);
                uint32_t va = state_eval(&a), vb = state_eval(&b);
                n++;
                if (va > vb) win++; else if (va == vb) tie++;
            }
        }
    } else { /* board_len == 0: C(48,5) = 1,712,304 boards, incremental */
        HandState h1s, h2s;
        state_init(&h1s); state_add_w7(&h1s, h1a); state_add_w7(&h1s, h1b);
        state_init(&h2s); state_add_w7(&h2s, h2a); state_add_w7(&h2s, h2b);
        for (int i = 0; i < D; ++i) {
            HandState a1 = h1s, b1 = h2s;
            state_add_w7(&a1, deck[i]); state_add_w7(&b1, deck[i]);
            for (int j = i + 1; j < D; ++j) {
                HandState a2 = a1, b2 = b1;
                state_add_w7(&a2, deck[j]); state_add_w7(&b2, deck[j]);
                for (int k = j + 1; k < D; ++k) {
                    HandState a3 = a2, b3 = b2;
                    state_add_w7(&a3, deck[k]); state_add_w7(&b3, deck[k]);
                    for (int l = k + 1; l < D; ++l) {
                        HandState a4 = a3, b4 = b3;
                        state_add_w7(&a4, deck[l]); state_add_w7(&b4, deck[l]);
                        for (int m = l + 1; m < D; ++m) {
                            HandState a5 = a4, b5 = b4;
                            state_add_w7(&a5, deck[m]); state_add_w7(&b5, deck[m]);
                            uint32_t va = state_eval(&a5), vb = state_eval(&b5);
                            n++;
                            if (va > vb) win++; else if (va == vb) tie++;
                        }
                    }
                }
            }
        }
    }

    out->n = n;
    out->win = win;
    out->tie = tie;
    out->lose = n - win - tie;
    out->equity = n ? ((double)win + 0.5 * (double)tie) / (double)n : 0.0;
    return 0;
}

/* ============================================================================
 * Deterministic Monte Carlo matching w7-equity.mjs (mulberry32 + exact shuffle)
 * ============================================================================ */

static inline uint32_t mulberry32_next(uint32_t *state) {
    uint32_t t = (*state += 0x6d2b79f5u);
    uint32_t x = t;
    x = (x ^ (x >> 15)) * (x | 1u);
    x ^= x + ((x ^ (x >> 7)) * (x | 61u));
    return x ^ (x >> 14);
}

int eq_equity_mc_w7(uint8_t h1a, uint8_t h1b, uint8_t h2a, uint8_t h2b,
                    const uint8_t *board, int32_t board_len,
                    int32_t iters, uint32_t seed, EqResult *out) {
    if (!out || board_len < 0 || board_len > 5 || (board_len > 0 && !board) || iters < 0) return -1;
    if (board_len == 5) return eq_equity_exact_w7(h1a, h1b, h2a, h2b, board, 5, out);
    if (EQ_UNLIKELY(atomic_load_explicit(&g_tables_ready, memory_order_acquire) != 2)) eq_init_tables();

    uint8_t tmp[52];
    int L = build_deck_minus_w7(h1a, h1b, h2a, h2b, board, board_len, tmp);
    if (L < 0) return -1;
    int need = 5 - board_len;

    HandState base1, base2;
    state_init(&base1); state_add_w7(&base1, h1a); state_add_w7(&base1, h1b);
    state_init(&base2); state_add_w7(&base2, h2a); state_add_w7(&base2, h2b);
    for (int i = 0; i < board_len; ++i) {
        state_add_w7(&base1, board[i]);
        state_add_w7(&base2, board[i]);
    }

    uint32_t rng = seed;
    int64_t win = 0, tie = 0;

    for (int32_t it = 0; it < iters; ++it) {
        for (int k = 0; k < need; ++k) {
            uint32_t r = mulberry32_next(&rng);
            int j = k + (int)(((uint64_t)r * (uint64_t)(L - k)) >> 32);
            uint8_t sw = tmp[k]; tmp[k] = tmp[j]; tmp[j] = sw;
        }
        HandState a = base1, b = base2;
        for (int k = 0; k < need; ++k) {
            state_add_w7(&a, tmp[k]);
            state_add_w7(&b, tmp[k]);
        }
        uint32_t va = state_eval(&a);
        uint32_t vb = state_eval(&b);
        if (va > vb) win++;
        else if (va == vb) tie++;
    }

    out->n = iters;
    out->win = win;
    out->tie = tie;
    out->lose = (int64_t)iters - win - tie;
    out->equity = iters ? ((double)win + 0.5 * (double)tie) / (double)iters : 0.0;
    return 0;
}

/* ============================================================================
 * R4S encoding (card = (rank << 2) | suit): eval_r4s, boardInfo, heroEquity
 * ============================================================================ */

static inline uint32_t eval_r4s_inline(const uint8_t *cards, int32_t n) {
    uint32_t m1 = 0, m2 = 0, m3 = 0, m4 = 0, sc = 0;
    uint16_t sm[4] = {0, 0, 0, 0};
    for (int32_t i = 0; i < n; ++i) {
        uint8_t c = cards[i];
        uint32_t r = c >> 2;
        uint32_t s = c & 3u;
        uint32_t bit = 1u << r;
        m4 |= m3 & bit;
        m3 |= m2 & bit;
        m2 |= m1 & bit;
        m1 |= bit;
        sm[s] |= (uint16_t)bit;
        sc += 1u << (s * 8);
    }
    return eval_from_masks(m1, m2, m3, m4, sc, sm);
}

uint32_t eq_eval_r4s(const uint8_t *cards, int32_t n) {
    if (!cards || n < 5 || n > 7) return 0u;
    for (int32_t i = 0; i < n; ++i) if (EQ_UNLIKELY(cards[i] >= 52u)) return 0u;
    if (EQ_UNLIKELY(atomic_load_explicit(&g_tables_ready, memory_order_acquire) != 2)) eq_init_tables();
    return eval_r4s_inline(cards, n);
}

/* Sorting helper for board_info (max 1176 items): introsort/insertion+shell or qsort.
 * Packing ((uint64_t)val << 16) | combo_idx lets us sort 1176 uint64_t keys ultra-fast! */
static void sort_u64_pair(uint64_t *a, int n) {
    /* Radix / shell sort on <= 1176 elements: shell sort with Ciura gaps is ~12 us, 0 allocations! */
    static const int gaps[] = { 701, 301, 132, 57, 23, 10, 4, 1 };
    for (int g = 0; g < 8; ++g) {
        int gap = gaps[g];
        for (int i = gap; i < n; ++i) {
            uint64_t v = a[i];
            int j = i;
            while (j >= gap && a[j - gap] > v) {
                a[j] = a[j - gap];
                j -= gap;
            }
            a[j] = v;
        }
    }
}

int eq_board_info_r4s(const uint8_t *board, int32_t board_len, EqBoardInfo *out) {
    if (!board || !out || board_len < 3 || board_len > 5) return -1;
    if (EQ_UNLIKELY(atomic_load_explicit(&g_tables_ready, memory_order_acquire) != 2)) eq_init_tables();

    uint64_t dead_mask = 0;
    uint32_t b_rmask = 0;
    uint32_t b_m1 = 0, b_m2 = 0, b_m3 = 0, b_m4 = 0, b_sc = 0;
    uint16_t b_sm[4] = {0, 0, 0, 0};
    uint8_t  b_scnt[4] = {0, 0, 0, 0};
    int8_t   top_missing_rank[4];

    for (int32_t i = 0; i < board_len; ++i) {
        uint8_t c = board[i];
        if (c >= 52) return -1;
        dead_mask |= (1ULL << c);
        uint32_t r = c >> 2;
        uint32_t s = c & 3u;
        uint32_t bit = 1u << r;
        b_m4 |= b_m3 & bit;
        b_m3 |= b_m2 & bit;
        b_m2 |= b_m1 & bit;
        b_m1 |= bit;
        b_sm[s] |= (uint16_t)bit;
        b_sc += 1u << (s * 8);
        b_scnt[s]++;
        b_rmask |= bit;
    }

    for (int s = 0; s < 4; ++s) {
        int8_t top = 12;
        while (top >= 0 && (b_sm[s] & (1u << top))) top--;
        top_missing_rank[s] = top;
    }

    for (int i = 0; i < EQ_NUM_COMBOS; ++i) {
        out->pct[i] = -1.0f;
        out->flags[i] = 0;
    }

    uint64_t keyed[EQ_NUM_COMBOS];
    int32_t n_live = 0;
    const int check_draws = (board_len < 5);

    for (int i = 0; i < EQ_NUM_COMBOS; ++i) {
        uint8_t a = g_combo_a[i];
        uint8_t b = g_combo_b[i];
        if ((dead_mask >> a) & 1ULL) continue;
        if ((dead_mask >> b) & 1ULL) continue;

        out->live[n_live] = i;

        uint32_t ra = a >> 2, sa = a & 3u, ba = 1u << ra;
        uint32_t rb = b >> 2, sb = b & 3u, bb = 1u << rb;

        uint32_t m1 = b_m1, m2 = b_m2, m3 = b_m3, m4 = b_m4, sc = b_sc;
        uint16_t sm[4] = { b_sm[0], b_sm[1], b_sm[2], b_sm[3] };

        m4 |= m3 & ba; m3 |= m2 & ba; m2 |= m1 & ba; m1 |= ba;
        sm[sa] |= (uint16_t)ba;
        sc += 1u << (sa * 8);

        m4 |= m3 & bb; m3 |= m2 & bb; m2 |= m1 & bb; m1 |= bb;
        sm[sb] |= (uint16_t)bb;
        sc += 1u << (sb * 8);

        uint32_t val = eval_from_masks(m1, m2, m3, m4, sc, sm);
        keyed[n_live] = ((uint64_t)val << 16) | (uint64_t)i;
        n_live++;

        if (check_draws && (val >> 24) < 4u) {
            uint8_t f = 0;
            /* Flush draw & nut flush draw (exact match with ranges-v5.mjs lines 67-70) */
            if (sa == sb) {
                if (2 + b_scnt[sa] == 4) {
                    f |= 1u;
                    if ((int8_t)ra == top_missing_rank[sa] || (int8_t)rb == top_missing_rank[sa]) f |= 4u;
                }
            } else {
                if (1 + b_scnt[sa] == 4) {
                    f |= 1u;
                    if ((int8_t)ra == top_missing_rank[sa]) f |= 4u;
                }
                if (1 + b_scnt[sb] == 4) {
                    f |= 1u;
                    if ((int8_t)rb == top_missing_rank[sb]) f |= 4u;
                }
            }
            /* Straight draw (OESD/2+ outs => bit 1, gutshot => bit 2) */
            uint32_t rm = b_rmask | ba | bb;
            f |= g_str_draw_flag[rm];
            out->flags[i] = f;
        }
    }

    out->n_live = n_live;
    sort_u64_pair(keyed, n_live);

    double denom = (double)(n_live > 1 ? n_live - 1 : 1);
    for (int32_t k = 0; k < n_live; ) {
        uint32_t vk = (uint32_t)(keyed[k] >> 16);
        int32_t e = k;
        while (e + 1 < n_live && (uint32_t)(keyed[e + 1] >> 16) == vk) e++;
        float p = (float)(((double)(k + e) / 2.0) / denom);
        for (int32_t q = k; q <= e; ++q) {
            out->pct[(int32_t)(keyed[q] & 0xffffu)] = p;
        }
        k = e + 1;
    }

    return 0;
}

/* ============================================================================
 * heroEquity(boardIds, ha, hb, wCombo) matching ranges-v5.mjs lines 253-289
 * ============================================================================ */

static uint32_t fnv1a_cards(const uint8_t *a, int n) {
    uint32_t h = 2166136261u;
    for (int i = 0; i < n; ++i) {
        h ^= (uint32_t)a[i] + 1u;
        h *= 16777619u;
    }
    return h;
}

double eq_hero_equity_r4s(const uint8_t *board, int32_t board_len,
                          uint8_t ha, uint8_t hb,
                          const double w_combo[EQ_NUM_COMBOS]) {
    if (!board || !w_combo || board_len < 3 || board_len > 5 || ha >= 52u || hb >= 52u) return 0.5;
    for (int32_t i = 0; i < board_len; ++i) if (board[i] >= 52u) return 0.5;
    if (EQ_UNLIKELY(atomic_load_explicit(&g_tables_ready, memory_order_acquire) != 2)) eq_init_tables();

    uint8_t a = ha < hb ? ha : hb;
    uint8_t b = ha < hb ? hb : ha;

    uint64_t board_mask = 0;
    for (int32_t i = 0; i < board_len; ++i) board_mask |= (1ULL << board[i]);
    uint64_t dead_hero = board_mask | (1ULL << a) | (1ULL << b);

    /* Collect live villain combos with positive weight */
    int32_t live[EQ_NUM_COMBOS];
    int32_t n_live = 0;
    for (int i = 0; i < EQ_NUM_COMBOS; ++i) {
        if (((dead_hero >> g_combo_a[i]) & 1ULL) || ((dead_hero >> g_combo_b[i]) & 1ULL)) continue;
        if (!(w_combo[i] > 0.0)) continue;
        live[n_live++] = i;
    }
    if (n_live == 0) return 0.5;

    /* Collect remaining deck cards after board */
    uint8_t rest[52];
    int n_rest = 0;
    for (int c = 0; c < 52; ++c) {
        if (!((board_mask >> c) & 1ULL)) rest[n_rest++] = (uint8_t)c;
    }

    /* Build deterministic runouts identical to ranges-v5.mjs runoutTable() */
    uint8_t runs[49 * 3][2];
    int run_len = 5 - board_len;
    int n_runs = 0;

    if (board_len == 5) {
        n_runs = 1;
    } else if (board_len == 4) {
        for (int i = 0; i < n_rest; ++i) {
            runs[n_runs][0] = rest[i];
            n_runs++;
        }
    } else { /* flop: each turn + 3 deterministic rivers */
        uint8_t seq[4];
        seq[0] = board[0]; seq[1] = board[1]; seq[2] = board[2];
        for (int ti = 0; ti < n_rest; ++ti) {
            uint8_t tc = rest[ti];
            uint8_t rv[52];
            int n_rv = 0;
            for (int ri = 0; ri < n_rest; ++ri) {
                if (rest[ri] != tc) rv[n_rv++] = rest[ri];
            }
            seq[3] = tc;
            uint32_t h = fnv1a_cards(seq, 4);
            uint8_t picked[3];
            int np = 0;
            while (np < 3) {
                h = (h ^ (h >> 15)) * 2246822507u;
                uint8_t c = rv[h % (uint32_t)n_rv];
                int dup = 0;
                for (int p = 0; p < np; ++p) if (picked[p] == c) { dup = 1; break; }
                if (!dup) picked[np++] = c;
            }
            for (int p = 0; p < 3; ++p) {
                runs[n_runs][0] = tc;
                runs[n_runs][1] = picked[p];
                n_runs++;
            }
        }
    }

    double num = 0.0, den = 0.0;
    uint8_t full[7];
    for (int i = 0; i < board_len; ++i) full[i + 2] = board[i];

    for (int k = 0; k < n_runs; ++k) {
        uint64_t rmask = 0;
        int skip = 0;
        for (int j = 0; j < run_len; ++j) {
            uint8_t rc = runs[k][j];
            if (rc == a || rc == b) { skip = 1; break; }
            full[2 + board_len + j] = rc;
            rmask |= (1ULL << rc);
        }
        if (skip) continue;

        /* Precompute 5-card board mask state once per runout! */
        uint32_t bm1 = 0, bm2 = 0, bm3 = 0, bm4 = 0, bsc = 0;
        uint16_t bsm[4] = {0, 0, 0, 0};
        for (int j = 2; j < 7; ++j) {
            uint8_t c = full[j];
            uint32_t r = c >> 2, s = c & 3u, bit = 1u << r;
            bm4 |= bm3 & bit; bm3 |= bm2 & bit; bm2 |= bm1 & bit; bm1 |= bit;
            bsm[s] |= (uint16_t)bit;
            bsc += 1u << (s * 8);
        }

        /* Eval hero */
        uint32_t hv;
        {
            uint32_t m1 = bm1, m2 = bm2, m3 = bm3, m4 = bm4, sc = bsc;
            uint16_t sm[4] = { bsm[0], bsm[1], bsm[2], bsm[3] };
            uint32_t ba = 1u << (a >> 2), sa = a & 3u;
            m4 |= m3 & ba; m3 |= m2 & ba; m2 |= m1 & ba; m1 |= ba; sm[sa] |= (uint16_t)ba; sc += 1u << (sa * 8);
            uint32_t bb = 1u << (b >> 2), sb = b & 3u;
            m4 |= m3 & bb; m3 |= m2 & bb; m2 |= m1 & bb; m1 |= bb; sm[sb] |= (uint16_t)bb; sc += 1u << (sb * 8);
            hv = eval_from_masks(m1, m2, m3, m4, sc, sm);
        }

        /* Eval each live villain combo */
        for (int li = 0; li < n_live; ++li) {
            int ci = live[li];
            uint8_t va = g_combo_a[ci], vb = g_combo_b[ci];
            if (((rmask >> va) & 1ULL) || ((rmask >> vb) & 1ULL)) continue;
            uint32_t m1 = bm1, m2 = bm2, m3 = bm3, m4 = bm4, sc = bsc;
            uint16_t sm[4] = { bsm[0], bsm[1], bsm[2], bsm[3] };
            uint32_t ba = 1u << (va >> 2), sa = va & 3u;
            m4 |= m3 & ba; m3 |= m2 & ba; m2 |= m1 & ba; m1 |= ba; sm[sa] |= (uint16_t)ba; sc += 1u << (sa * 8);
            uint32_t bb = 1u << (vb >> 2), sb = vb & 3u;
            m4 |= m3 & bb; m3 |= m2 & bb; m2 |= m1 & bb; m1 |= bb; sm[sb] |= (uint16_t)bb; sc += 1u << (sb * 8);
            uint32_t vv = eval_from_masks(m1, m2, m3, m4, sc, sm);
            double wi = w_combo[ci];
            den += wi;
            if (hv > vv) num += wi;
            else if (hv == vv) num += wi * 0.5;
        }
    }

    return den > 0.0 ? num / den : 0.5;
}

static inline uint64_t eq_splitmix64(uint64_t *state) {
    uint64_t z = (*state += 0x9E3779B97F4A7C15ULL);
    z = (z ^ (z >> 30)) * 0xBF58476D1CE4E5B9ULL;
    z = (z ^ (z >> 27)) * 0x94D049BB133111EBULL;
    return z ^ (z >> 31);
}

static inline void mw_accum_board(const HandState *b5,
                                  int32_t n_alive,
                                  const uint8_t *holes_w7,
                                  int32_t n_layers,
                                  const uint16_t *layer_masks,
                                  const double *layer_net,
                                  double *payouts) {
    uint32_t scores[10];
    for (int32_t p = 0; p < n_alive; ++p) {
        scores[p] = eval_board_plus_hole(b5, holes_w7[2 * p], holes_w7[2 * p + 1]);
    }
    for (int32_t l = 0; l < n_layers; ++l) {
        uint32_t mask = (uint32_t)layer_masks[l];
        if (EQ_UNLIKELY(mask == 0u)) continue;
        if ((mask & (mask - 1u)) == 0u) {
            payouts[EQ_CTZ32(mask)] += layer_net[l];
            continue;
        }
        uint32_t m = mask;
        uint32_t max_sc = 0u;
        uint32_t win_mask = 0u;
        while (m != 0u) {
            uint32_t p = (uint32_t)EQ_CTZ32(m);
            m &= m - 1u;
            uint32_t sc = scores[p];
            if (sc > max_sc) {
                max_sc = sc;
                win_mask = 1u << p;
            } else if (sc == max_sc) {
                win_mask |= 1u << p;
            }
        }
        if (EQ_LIKELY((win_mask & (win_mask - 1u)) == 0u)) {
            payouts[EQ_CTZ32(win_mask)] += layer_net[l];
        } else {
            uint32_t w = (uint32_t)EQ_POPCNT32(win_mask);
            double share = layer_net[l] / (double)w;
            while (win_mask != 0u) {
                uint32_t p = (uint32_t)EQ_CTZ32(win_mask);
                win_mask &= win_mask - 1u;
                payouts[p] += share;
            }
        }
    }
}

int eq_multiway_eval_w7(int32_t n_alive,
                        const uint8_t *holes_w7,
                        const uint8_t *deck_w7, int32_t deck_len,
                        const uint8_t *known_w7, int32_t known_len,
                        int32_t n_layers,
                        const uint16_t *layer_masks,
                        const double *layer_net,
                        int32_t mc_iters,
                        uint64_t seed,
                        double *out_payouts) {
    if (!holes_w7 || !layer_masks || !layer_net || !out_payouts) return -1;
    if (n_alive < 2 || n_alive > 10 || n_layers <= 0 || n_layers > 10) return -2;
    if (known_len < 0 || known_len > 5) return -3;
    int32_t need = 5 - known_len;
    if (need > 0 && (!deck_w7 || deck_len < need || deck_len > 52)) return -4;
    if (EQ_UNLIKELY(atomic_load_explicit(&g_tables_ready, memory_order_acquire) != 2)) eq_init_tables();

    for (int32_t p = 0; p < n_alive; ++p) out_payouts[p] = 0.0;

    HandState base_st;
    state_init(&base_st);
    for (int32_t i = 0; i < known_len; ++i) {
        if (EQ_UNLIKELY(known_w7[i] >= 52u)) return -5;
        state_add_w7(&base_st, known_w7[i]);
    }
    for (int32_t i = 0; i < 2 * n_alive; ++i) {
        if (EQ_UNLIKELY(holes_w7[i] >= 52u)) return -6;
    }

    if (need == 0) {
        mw_accum_board(&base_st, n_alive, holes_w7, n_layers, layer_masks, layer_net, out_payouts);
        return 0;
    }
    if (need == 1) {
        for (int32_t i = 0; i < deck_len; ++i) {
            HandState st1 = base_st;
            state_add_w7(&st1, deck_w7[i]);
            mw_accum_board(&st1, n_alive, holes_w7, n_layers, layer_masks, layer_net, out_payouts);
        }
        double inv = 1.0 / (double)deck_len;
        for (int32_t p = 0; p < n_alive; ++p) out_payouts[p] *= inv;
        return 0;
    }
    if (need == 2) {
        int64_t count = 0;
        for (int32_t i = 0; i < deck_len; ++i) {
            HandState st1 = base_st;
            state_add_w7(&st1, deck_w7[i]);
            for (int32_t j = i + 1; j < deck_len; ++j) {
                HandState st2 = st1;
                state_add_w7(&st2, deck_w7[j]);
                mw_accum_board(&st2, n_alive, holes_w7, n_layers, layer_masks, layer_net, out_payouts);
                count++;
            }
        }
        double inv = count > 0 ? (1.0 / (double)count) : 0.0;
        for (int32_t p = 0; p < n_alive; ++p) out_payouts[p] *= inv;
        return 0;
    }

    /* need >= 3: deterministic SplitMix64 + Lemire fast-range Monte Carlo */
    if (mc_iters <= 0) mc_iters = 1;
    uint8_t d[52];
    for (int32_t i = 0; i < deck_len; ++i) d[i] = deck_w7[i];
    uint64_t rng = seed;
    for (int32_t it = 0; it < mc_iters; ++it) {
        HandState st = base_st;
        for (int32_t step = 0; step < need; ++step) {
            uint64_t r = eq_splitmix64(&rng);
            uint32_t rem = (uint32_t)(deck_len - step);
            int32_t j = step + (int32_t)(((uint64_t)(uint32_t)r * (uint64_t)rem) >> 32);
            uint8_t tmp = d[step];
            d[step] = d[j];
            d[j] = tmp;
            state_add_w7(&st, d[step]);
        }
        mw_accum_board(&st, n_alive, holes_w7, n_layers, layer_masks, layer_net, out_payouts);
    }
    double inv = 1.0 / (double)mc_iters;
    for (int32_t p = 0; p < n_alive; ++p) out_payouts[p] *= inv;
    return 0;
}
