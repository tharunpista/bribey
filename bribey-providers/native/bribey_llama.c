/* Bribey's direct local runtime: loads a GGUF file in-process and answers a chat, with no server.
 * Compiled against the llama.cpp headers that build.rs finds; it calls llama.cpp itself, so Rust never mirrors
 * llama.cpp's struct layouts. Greedy decoding; the caller owns every buffer it passes in. */
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include "llama.h"
#include "ggml-backend.h"

typedef struct {
    struct llama_model *model;
    struct llama_context *ctx;
    const struct llama_vocab *vocab;
    int n_ctx;
    const unsigned char *cancel; /* the running call's flag; NULL between calls */
    /* Checkpoint near the end of the last prompt: its first n_kept tokens are still in memory, and `state` holds the part
     * (recurrent/hybrid, sliding window) that cannot be rewound by removing positions. */
    llama_token *kept;
    uint8_t *state;
    size_t state_len;
    int n_kept;
} bribey_h;

/* Tokens left after the checkpoint: the template's generation prompt is not repeated in the next turn's history. */
#define BRIBEY_CHECKPOINT_TAIL 16

/* How many leading tokens of `next` the checkpoint covers: all of `kept` or nothing, always leaving one to decode. */
int bribey_reusable(const int *kept, int n_kept, const int *next, int n_next) {
    if (n_kept <= 0 || n_kept >= n_next || memcmp(kept, next, (size_t)n_kept * sizeof *kept) != 0) return 0;
    return n_kept;
}

static bool decode(bribey_h *h, llama_token *toks, int n) {
    return n <= 0 || llama_decode(h->ctx, llama_batch_get_one(toks, n)) == 0;
}

/* Reads the prompt, restoring the checkpoint when this prompt starts with it. One checkpoint per model: a side call with
 * a different prompt (summary, subagent) replaces it. */
static bool read_prompt(bribey_h *h, llama_token *toks, int nt, int *reused) {
    llama_memory_t mem = llama_get_memory(h->ctx);
    int from = bribey_reusable(h->kept, h->n_kept, toks, nt);
    if (from && !(llama_state_seq_set_data_ext(h->ctx, h->state, h->state_len, 0, LLAMA_STATE_SEQ_FLAGS_PARTIAL_ONLY)
                  && llama_memory_seq_rm(mem, 0, from, -1)))
        from = 0;
    if (!from) { llama_memory_clear(mem, true); h->n_kept = 0; }
    *reused = from;

    int at = nt - BRIBEY_CHECKPOINT_TAIL;
    if (at > from) {
        if (!decode(h, toks + from, at - from)) { h->n_kept = 0; return false; }
        h->n_kept = 0;
        size_t len = llama_state_seq_get_size_ext(h->ctx, 0, LLAMA_STATE_SEQ_FLAGS_PARTIAL_ONLY);
        uint8_t *state = realloc(h->state, len ? len : 1);
        if (state) h->state = state;
        llama_token *kept = realloc(h->kept, (size_t)at * sizeof *kept);
        if (kept) h->kept = kept;
        if (len && state && kept) {
            h->state_len = llama_state_seq_get_data_ext(h->ctx, state, len, 0, LLAMA_STATE_SEQ_FLAGS_PARTIAL_ONLY);
            memcpy(kept, toks, (size_t)at * sizeof *kept);
            if (h->state_len) h->n_kept = at;
        }
        from = at;
    }
    return decode(h, toks + from, nt - from);
}

static bool is_cancelled(const unsigned char *flag) {
    return flag && __atomic_load_n(flag, __ATOMIC_SEQ_CST);
}

/* Stops llama_decode part way (CPU backend). */
static bool abort_decode(void *hp) {
    return is_cancelled(((bribey_h *)hp)->cancel);
}

/* Returning false stops a model load. */
static bool keep_loading(float progress, void *flag) {
    (void)progress;
    return !is_cancelled(flag);
}

/* llama.cpp logs to stderr by default; that would draw over the full-screen interface. Errors still come back via err. */
static void quiet_log(enum ggml_log_level level, const char *text, void *user) {
    (void)level; (void)text; (void)user;
}

static void set_err(char *err, int n, const char *msg) {
    if (err && n > 0) snprintf(err, (size_t)n, "%s", msg);
}

/* Shared with bribey_asr.c: registering the plugin backends twice would list every device twice. */
static void backend_init_once(void) {
    llama_log_set(quiet_log, NULL);
    /* Plugin backends (CPU variants, CUDA) load from the runtime folder; without this llama.cpp has none. */
#ifdef BRIBEY_BACKEND_DIR
    ggml_backend_load_all_from_path(BRIBEY_BACKEND_DIR);
#else
    ggml_backend_load_all();
#endif
    llama_backend_init();
}

void bribey_backend_init(void) {
    static pthread_once_t once = PTHREAD_ONCE_INIT;
    pthread_once(&once, backend_init_once);
}

void *bribey_load(const char *path, int n_gpu_layers, int n_ctx, const unsigned char *cancel, char *err, int errlen) {
    bribey_backend_init();
    struct llama_model_params mp = llama_model_default_params();
    mp.n_gpu_layers = n_gpu_layers;
    mp.progress_callback = keep_loading;
    mp.progress_callback_user_data = (void *)cancel;
    struct llama_model *m = llama_model_load_from_file(path, mp);
    if (!m) { set_err(err, errlen, "llama.cpp could not load this GGUF file"); return NULL; }
    struct llama_context_params cp = llama_context_default_params();
    cp.n_ctx = (uint32_t)n_ctx;
    cp.n_batch = (uint32_t)n_ctx;
    /* llama.cpp defaults to 4 threads. One per physical core, as in bribey_asr.c. */
    long cpus = sysconf(_SC_NPROCESSORS_ONLN);
    cp.n_threads = cp.n_threads_batch = cpus > 16 ? 8 : cpus > 1 ? (int)(cpus / 2) : 1;
    struct llama_context *c = llama_init_from_model(m, cp);
    if (!c) { llama_model_free(m); set_err(err, errlen, "llama.cpp could not create a context (not enough memory?)"); return NULL; }
    bribey_h *h = calloc(1, sizeof *h);
    if (!h) { llama_free(c); llama_model_free(m); set_err(err, errlen, "out of memory"); return NULL; }
    h->model = m;
    h->ctx = c;
    h->vocab = llama_model_get_vocab(m);
    h->n_ctx = n_ctx;
    llama_set_abort_callback(c, abort_decode, h);
    return h;
}

static int chat(bribey_h *h, int n_msg, const char **roles, const char **contents, int max_tokens,
                char *out, int outlen, int *prompt_tokens, int *completion_tokens, int *reused_tokens, char *err, int errlen) {
    if (!h || n_msg <= 0) { set_err(err, errlen, "no model or no messages"); return 1; }
    struct llama_chat_message *msgs = calloc((size_t)n_msg, sizeof *msgs);
    if (!msgs) { set_err(err, errlen, "out of memory"); return 1; }
    for (int i = 0; i < n_msg; i++) { msgs[i].role = roles[i]; msgs[i].content = contents[i]; }

    const char *tmpl = llama_model_chat_template(h->model, NULL);
    int need = llama_chat_apply_template(tmpl, msgs, (size_t)n_msg, true, NULL, 0);
    if (need <= 0) { free(msgs); set_err(err, errlen, "the model has no usable chat template"); return 1; }
    char *prompt = malloc((size_t)need + 1);
    if (!prompt) { free(msgs); set_err(err, errlen, "out of memory"); return 1; }
    llama_chat_apply_template(tmpl, msgs, (size_t)n_msg, true, prompt, need);
    free(msgs);

    int cap = need + 16;
    llama_token *toks = malloc(sizeof(llama_token) * (size_t)cap);
    int nt = toks ? llama_tokenize(h->vocab, prompt, need, toks, cap, true, true) : -1;
    if (nt < 0 && toks) {
        cap = -nt;
        llama_token *bigger = realloc(toks, sizeof(llama_token) * (size_t)cap);
        if (!bigger) { free(toks); toks = NULL; } else { toks = bigger; nt = llama_tokenize(h->vocab, prompt, need, toks, cap, true, true); }
    }
    free(prompt);
    if (!toks || nt <= 0) { free(toks); set_err(err, errlen, "could not tokenize the prompt"); return 1; }
    if (nt + max_tokens > h->n_ctx) {
        free(toks);
        /* context.rs matches on "longer than the model context". */
        if (err && errlen > 0)
            snprintf(err, (size_t)errlen,
                     "the conversation is longer than the model context (prompt %d + reply %d tokens, context %d); "
                     "start a new conversation with /clear", nt, max_tokens, h->n_ctx);
        return 1;
    }

    if (!read_prompt(h, toks, nt, reused_tokens)) {
        free(toks);
        set_err(err, errlen, "llama.cpp failed to read the prompt");
        return 1;
    }
    free(toks);

    struct llama_sampler *smpl = llama_sampler_chain_init(llama_sampler_chain_default_params());
    llama_sampler_chain_add(smpl, llama_sampler_init_greedy());
    size_t olen = 0;
    int produced = 0;
    if (outlen > 0) out[0] = 0;
    for (; produced < max_tokens && !is_cancelled(h->cancel); produced++) {
        llama_token t = llama_sampler_sample(smpl, h->ctx, -1);
        if (llama_vocab_is_eog(h->vocab, t)) break;
        char piece[256];
        int pl = llama_token_to_piece(h->vocab, t, piece, (int)sizeof piece, 0, false);
        if (pl > 0 && olen + (size_t)pl + 1 < (size_t)outlen) {
            memcpy(out + olen, piece, (size_t)pl);
            olen += (size_t)pl;
            out[olen] = 0;
        }
        llama_token one = t;
        if (llama_decode(h->ctx, llama_batch_get_one(&one, 1)) != 0) break;
    }
    llama_sampler_free(smpl);
    *prompt_tokens = nt;
    *completion_tokens = produced;
    return 0;
}

/* Returns 0 on success, 1 on failure, 2 when *cancel was set. out receives the reply text; *prompt_tokens and
 * *completion_tokens get the counts. */
int bribey_chat(void *hp, int n_msg, const char **roles, const char **contents, int max_tokens,
                char *out, int outlen, int *prompt_tokens, int *completion_tokens,
                int *reused_tokens, const unsigned char *cancel, char *err, int errlen) {
    bribey_h *h = (bribey_h *)hp;
    if (h) h->cancel = cancel;
    int rc = chat(h, n_msg, roles, contents, max_tokens, out, outlen, prompt_tokens, completion_tokens, reused_tokens, err, errlen);
    if (h) h->cancel = NULL;
    return is_cancelled(cancel) ? 2 : rc;
}

void bribey_free(void *hp) {
    bribey_h *h = (bribey_h *)hp;
    if (!h) return;
    llama_free(h->ctx);
    llama_model_free(h->model);
    free(h->kept);
    free(h->state);
    free(h);
}
