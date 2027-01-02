/* Bribey's direct local runtime: loads a GGUF file in-process and answers a chat, with no server.
 * Compiled against the llama.cpp headers that build.rs finds; it calls llama.cpp itself, so Rust never mirrors
 * llama.cpp's struct layouts. The caller owns every buffer it passes in and frees the reply it gets back. */
#include <dlfcn.h>
#include <pthread.h>
#include <time.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include "llama.h"
#include "ggml-backend.h"

/* From bribey_chat.cpp. */
void *bribey_tmpl(const struct llama_model *model);
void bribey_tmpl_free(void *t);
void *bribey_render(void *t, const struct llama_vocab *vocab, int n, const char **roles, const char **contents,
                    int thinking, char *err, int errlen);
int bribey_parts(const void *p);
const char *bribey_part(const void *p, int i, int *is_input);
int bribey_preserved(const void *p, const char *piece);
long bribey_stop_at(const void *p, const char *text, size_t len);
void *bribey_reply_new(void);
void bribey_reply_push(void *r, const char *piece, llama_token token);
void bribey_reply_free(void *r);
char *bribey_answer(const void *p, void *reply, size_t len);
void bribey_render_free(void *p);
int bribey_fit(const char *path, struct llama_model_params *mp, struct llama_context_params *cp);

/* When the running call must give up: the caller's flag or its deadline (0 = none). */
typedef struct { const unsigned char *cancel; long long deadline_ms; } bribey_stop;

static long long now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (long long)t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

typedef struct {
    void *tmpl;
    char where[128]; /* where the weights run, shown to the user */
    struct llama_model *model;
    struct llama_context *ctx;
    const struct llama_vocab *vocab;
    int n_ctx;
    bribey_stop stop; /* the running call's; zero between calls */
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

static bool stopped(const bribey_stop *s);

/* In small batches, so a cancel or a deadline is seen part way through a prompt on the GPU too. */
static bool decode(bribey_h *h, llama_token *toks, int n) {
    for (int at = 0; at < n; at += 512) {
        if (stopped(&h->stop) || llama_decode(h->ctx, llama_batch_get_one(toks + at, n - at < 512 ? n - at : 512)) != 0) return false;
    }
    return true;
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

static bool stopped(const bribey_stop *s) {
    return is_cancelled(s->cancel) || (s->deadline_ms && now_ms() >= s->deadline_ms);
}

/* Stops llama_decode part way (CPU backend). */
static bool abort_decode(void *hp) {
    return stopped(&((bribey_h *)hp)->stop);
}

/* Returning false stops a model load. */
static bool keep_loading(float progress, void *stop) {
    (void)progress;
    return !stopped(stop);
}

/* llama.cpp logs to stderr by default; that would draw over the full-screen interface. Errors still come back via err. */
static void quiet_log(enum ggml_log_level level, const char *text, void *user) {
    (void)level; (void)text; (void)user;
}

static void set_err(char *err, int n, const char *msg) {
    if (err && n > 0) snprintf(err, (size_t)n, "%s", msg);
}

/* The CUDA backend needs NVIDIA's runtime libraries, which the llama.cpp bundle does not ship and the system may not
 * have on its library path. Loaded by full path first, the backend plugin then finds them already in the process. */
static void load_cuda_runtime(void) {
    const char *dirs[] = { getenv("BRIBEY_CUDA_DIR"), "", "/usr/local/cuda/lib64/", "/usr/local/lib/ollama/cuda_v13/" };
    const char *libs[] = { "libcudart.so.13", "libcublasLt.so.13", "libcublas.so.13" };
    for (size_t l = 0; l < sizeof libs / sizeof *libs; l++) {
        for (size_t d = 0; d < sizeof dirs / sizeof *dirs; d++) {
            if (!dirs[d]) continue;
            char path[4096];
            snprintf(path, sizeof path, "%s%s%s", dirs[d], d == 0 ? "/" : "", libs[l]);
            if (dlopen(path, RTLD_NOW | RTLD_GLOBAL)) break;
        }
    }
}

/* Shared with bribey_asr.c: registering the plugin backends twice would list every device twice. */
static void backend_init_once(void) {
    llama_log_set(quiet_log, NULL);
    load_cuda_runtime();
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

/* One attempt: on the CPU, on `layers` GPU layers, or (layers < 0) on whatever fits in free VRAM. */
static struct llama_context *open_model(const char *path, int layers, int n_ctx, bribey_stop *stop,
                                        struct llama_model **m, int *placed, bool *spilled) {
    static ggml_backend_dev_t no_device[1] = { NULL };
    struct llama_model_params mp = llama_model_default_params();
    struct llama_context_params cp = llama_context_default_params();
    cp.n_ctx = (uint32_t)n_ctx;
    /* Sliding-window models keep only their window, not a full-size cache: that memory holds layers instead. */
    cp.swa_full = false;
    cp.n_batch = n_ctx < 2048 ? (uint32_t)n_ctx : 2048;
    /* llama.cpp defaults to 4 threads. One per physical core, as in bribey_asr.c. */
    long cpus = sysconf(_SC_NPROCESSORS_ONLN);
    cp.n_threads = cp.n_threads_batch = cpus > 16 ? 8 : cpus > 1 ? (int)(cpus / 2) : 1;
    if (layers == 0) {
        mp.n_gpu_layers = 0;
        mp.devices = no_device;
        cp.offload_kqv = false;
        cp.op_offload = false;
    } else if (layers > 0) {
        mp.n_gpu_layers = layers;
    } else {
        int fit = bribey_fit(path, &mp, &cp);
        if (fit == 1) return NULL;
        *spilled = fit == 2;
    }
    llama_log_set(quiet_log, NULL); /* the fit swaps the logger */
    *placed = mp.n_gpu_layers;
    mp.progress_callback = keep_loading;
    mp.progress_callback_user_data = stop;
    *m = llama_model_load_from_file(path, mp);
    if (!*m) return NULL;
    struct llama_context *c = llama_init_from_model(*m, cp);
    if (!c) { llama_model_free(*m); *m = NULL; }
    return c;
}

void *bribey_load(const char *path, int n_gpu_layers, int n_ctx, const unsigned char *cancel, long long timeout_ms,
                  char *err, int errlen) {
    bribey_backend_init();
    bribey_stop stop = { cancel, timeout_ms > 0 ? now_ms() + timeout_ms : 0 };
    bool gpu = ggml_backend_dev_by_type(GGML_BACKEND_DEVICE_TYPE_GPU) != NULL;
    struct llama_model *m = NULL;
    int placed = 0;
    struct llama_context *c = NULL;
    bool spilled = false;
    if (gpu && n_gpu_layers != 0) c = open_model(path, n_gpu_layers, n_ctx, &stop, &m, &placed, &spilled);
    bool on_gpu = c && placed != 0;
    /* Weights larger than the card cannot all be on it, whatever the layer count says. */
    if (on_gpu) {
        size_t free_mem = 0, total = 0;
        ggml_backend_dev_memory(ggml_backend_dev_by_type(GGML_BACKEND_DEVICE_TYPE_GPU), &free_mem, &total);
        spilled = spilled || llama_model_size(m) > total;
    }
    if (!c && !stopped(&stop)) c = open_model(path, 0, n_ctx, &stop, &m, &placed, &spilled);
    if (!c) { set_err(err, errlen, "llama.cpp could not load this GGUF file (bad file, or not enough memory)"); return NULL; }
    bribey_h *h = calloc(1, sizeof *h);
    if (!h) { llama_free(c); llama_model_free(m); set_err(err, errlen, "out of memory"); return NULL; }
    h->model = m;
    h->ctx = c;
    h->vocab = llama_model_get_vocab(m);
    h->n_ctx = n_ctx;
    h->tmpl = bribey_tmpl(m);
    if (on_gpu && placed > 0 && placed <= llama_model_n_layer(m)) snprintf(h->where, sizeof h->where, "GPU (%d layers, the rest on CPU)", placed);
    else if (on_gpu) snprintf(h->where, sizeof h->where, spilled ? "GPU (all layers, some weights in system memory)" : "GPU (all layers)");
    else snprintf(h->where, sizeof h->where, "CPU%s", n_gpu_layers == 0 ? "" :
                  gpu ? " (GPU fallback: not enough free VRAM)" : " (GPU unavailable: no usable CUDA device or libraries)");
    llama_set_abort_callback(c, abort_decode, h);
    return h;
}

const char *bribey_where(const void *hp) { return ((const bribey_h *)hp)->where; }

/* The model file's own sampling default, else `fallback`. */
static float model_setting(const struct llama_model *m, enum llama_model_meta_key key, float fallback) {
    char buf[64];
    return llama_model_meta_val_str(m, llama_model_meta_key_str(key), buf, sizeof buf) > 0 ? strtof(buf, NULL) : fallback;
}

static struct llama_sampler *sampler(const bribey_h *h) {
    const struct llama_model *m = h->model;
    struct llama_sampler *s = llama_sampler_chain_init(llama_sampler_chain_default_params());
    float temp = model_setting(m, LLAMA_MODEL_META_KEY_SAMPLING_TEMP, 0.7f);
    /* Mild and short: a strong repeat penalty breaks JSON and code. */
    llama_sampler_chain_add(s, llama_sampler_init_penalties(llama_vocab_n_tokens(h->vocab),
        (int)model_setting(m, LLAMA_MODEL_META_KEY_SAMPLING_PENALTY_LAST_N, 64),
        model_setting(m, LLAMA_MODEL_META_KEY_SAMPLING_PENALTY_REPEAT, 1.05f), 0.0f, 0.0f));
    if (temp <= 0) { llama_sampler_chain_add(s, llama_sampler_init_greedy()); return s; }
    llama_sampler_chain_add(s, llama_sampler_init_top_k((int)model_setting(m, LLAMA_MODEL_META_KEY_SAMPLING_TOP_K, 40)));
    llama_sampler_chain_add(s, llama_sampler_init_top_p(model_setting(m, LLAMA_MODEL_META_KEY_SAMPLING_TOP_P, 0.95f), 1));
    llama_sampler_chain_add(s, llama_sampler_init_min_p(model_setting(m, LLAMA_MODEL_META_KEY_SAMPLING_MIN_P, 0.05f), 1));
    llama_sampler_chain_add(s, llama_sampler_init_temp(temp));
    llama_sampler_chain_add(s, llama_sampler_init_dist(LLAMA_DEFAULT_SEED));
    return s;
}

/* Growing byte string; NUL terminated. */
typedef struct { char *p; size_t len, cap; } bribey_str;
static bool push(bribey_str *s, const char *add, size_t n) {
    if (s->len + n + 1 > s->cap) {
        size_t cap = (s->len + n + 1) * 2;
        char *p = realloc(s->p, cap);
        if (!p) return false;
        s->p = p;
        s->cap = cap;
    }
    memcpy(s->p + s->len, add, n);
    s->len += n;
    s->p[s->len] = 0;
    return true;
}

/* Template text may hold special tokens; text the user or a file supplied is never read as one. */
static llama_token *tokenize(const bribey_h *h, const void *render, int *count) {
    llama_token *toks = NULL;
    int n = 0;
    for (int i = 0; i < bribey_parts(render); i++) {
        int is_input = 0;
        const char *text = bribey_part(render, i, &is_input);
        int len = (int)strlen(text);
        if (!len) continue;
        int cap = len + 8;
        llama_token *bigger = realloc(toks, sizeof *toks * (size_t)(n + cap));
        if (!bigger) { free(toks); return NULL; }
        toks = bigger;
        int got = llama_tokenize(h->vocab, text, len, toks + n, cap, n == 0, !is_input);
        if (got < 0) { free(toks); return NULL; }
        n += got;
    }
    if (n > 1 && toks[0] == llama_vocab_bos(h->vocab) && toks[1] == toks[0])
        memmove(toks, toks + 1, sizeof *toks * (size_t)--n);
    *count = n;
    return toks;
}

static int chat(bribey_h *h, int n_msg, const char **roles, const char **contents, int max_tokens, int thinking,
                char **out, int *prompt_tokens, int *completion_tokens, int *reused_tokens, char *err, int errlen) {
    if (!h || n_msg <= 0) { set_err(err, errlen, "no model or no messages"); return 1; }
    if (!h->tmpl) { set_err(err, errlen, "the model has no usable chat template"); return 1; }
    void *render = bribey_render(h->tmpl, h->vocab, n_msg, roles, contents, thinking, err, errlen);
    if (!render) return 1;
    int nt = 0, rc = 1;
    llama_token *toks = tokenize(h, render, &nt);
    struct llama_sampler *smpl = NULL;
    bribey_str raw = { 0 };
    void *reply = bribey_reply_new();
    if (!toks || nt <= 0) { set_err(err, errlen, "could not tokenize the prompt"); goto done; }
    if (nt + max_tokens > h->n_ctx) {
        /* context.rs matches on "longer than the model context". */
        if (err && errlen > 0)
            snprintf(err, (size_t)errlen,
                     "the conversation is longer than the model context (prompt %d + reply %d tokens, context %d); "
                     "start a new conversation with /clear", nt, max_tokens, h->n_ctx);
        goto done;
    }
    if (!read_prompt(h, toks, nt, reused_tokens)) { set_err(err, errlen, "llama.cpp failed to read the prompt"); goto done; }

    smpl = sampler(h);
    int produced = 0;
    if (!reply || !push(&raw, "", 0)) goto done;
    for (; produced < max_tokens && !stopped(&h->stop); produced++) {
        llama_token t = llama_sampler_sample(smpl, h->ctx, -1);
        if (llama_vocab_is_eog(h->vocab, t)) break;
        char piece[256];
        int pl = llama_token_to_piece(h->vocab, t, piece, (int)sizeof piece - 1, 0, true);
        if (pl > 0) {
            piece[pl] = 0;
            /* Other control tokens are left out of the reply. */
            if (llama_vocab_is_control(h->vocab, t) && !bribey_preserved(render, piece)) pl = 0;
            if (pl > 0) {
                if (!push(&raw, piece, (size_t)pl)) break;
                bribey_reply_push(reply, piece, t);
            }
            long cut = bribey_stop_at(render, raw.p, raw.len);
            if (cut >= 0) { raw.p[raw.len = (size_t)cut] = 0; produced++; break; }
        }
        llama_token one = t;
        if (llama_decode(h->ctx, llama_batch_get_one(&one, 1)) != 0) break;
    }
    *prompt_tokens = nt;
    *completion_tokens = produced;
    *out = bribey_answer(render, reply, raw.len);
    if (*out) rc = 0;
    else set_err(err, errlen, "out of memory");
done:
    if (smpl) llama_sampler_free(smpl);
    free(raw.p);
    free(toks);
    if (reply) bribey_reply_free(reply);
    bribey_render_free(render);
    return rc;
}

/* Returns 0 on success, 1 on failure, 2 when *cancel was set, 3 past the deadline. *out receives the reply, without
 * reasoning, for the caller to free(); *prompt_tokens and *completion_tokens get the counts. */
int bribey_chat(void *hp, int n_msg, const char **roles, const char **contents, int max_tokens, int thinking,
                char **out, int *prompt_tokens, int *completion_tokens, int *reused_tokens,
                const unsigned char *cancel, long long timeout_ms, char *err, int errlen) {
    bribey_h *h = (bribey_h *)hp;
    bribey_stop stop = { cancel, timeout_ms > 0 ? now_ms() + timeout_ms : 0 };
    if (h) h->stop = stop;
    int rc = chat(h, n_msg, roles, contents, max_tokens, thinking, out, prompt_tokens, completion_tokens, reused_tokens, err, errlen);
    if (h) h->stop = (bribey_stop){ 0 };
    return is_cancelled(cancel) ? 2 : stopped(&stop) ? 3 : rc;
}

void bribey_free(void *hp) {
    bribey_h *h = (bribey_h *)hp;
    if (!h) return;
    if (h->tmpl) bribey_tmpl_free(h->tmpl);
    llama_free(h->ctx);
    llama_model_free(h->model);
    free(h->kept);
    free(h->state);
    free(h);
}

/* Text embeddings, apart from the chat model: another model, its own context, nothing shared but the backends. */
typedef struct { struct llama_model *model; struct llama_context *ctx; } bribey_embed_h;

/* A passage is a few hundred tokens; a longer input is cut here. */
#define BRIBEY_EMBED_CTX 2048

void bribey_embed_free(void *hp) {
    bribey_embed_h *h = (bribey_embed_h *)hp;
    if (!h) return;
    llama_free(h->ctx);
    llama_model_free(h->model);
    free(h);
}

/* `gpu`: only on the GPU, and only with room for twice the weights and 1 GiB more, so it never crowds a chat model. */
void *bribey_embed_load(const char *path, int gpu, char *err, int errlen) {
    static ggml_backend_dev_t no_device[1] = { NULL };
    bribey_backend_init();
    struct llama_model_params mp = llama_model_default_params();
    if (gpu) {
        ggml_backend_dev_t dev = ggml_backend_dev_by_type(GGML_BACKEND_DEVICE_TYPE_GPU);
        size_t free_mem = 0, total = 0;
        FILE *f = dev ? fopen(path, "rb") : NULL;
        long size = f && fseek(f, 0, SEEK_END) == 0 ? ftell(f) : -1;
        if (f) fclose(f);
        if (dev) ggml_backend_dev_memory(dev, &free_mem, &total);
        if (size <= 0 || free_mem < 2 * (size_t)size + (1u << 30)) { set_err(err, errlen, "no room on the GPU"); return NULL; }
        mp.n_gpu_layers = 999;
    } else {
        mp.n_gpu_layers = 0;
        mp.devices = no_device;
    }
    bribey_embed_h *h = calloc(1, sizeof *h);
    if (!h) { set_err(err, errlen, "out of memory"); return NULL; }
    h->model = llama_model_load_from_file(path, mp);
    if (!h->model) { free(h); set_err(err, errlen, "llama.cpp could not load the embedding model"); return NULL; }
    struct llama_context_params cp = llama_context_default_params();
    /* The pooling type stays the model file's own. Pooling needs the whole input in one physical batch. */
    cp.embeddings = true;
    cp.n_ctx = cp.n_batch = cp.n_ubatch = BRIBEY_EMBED_CTX;
    cp.offload_kqv = cp.op_offload = gpu != 0;
    long cpus = sysconf(_SC_NPROCESSORS_ONLN);
    cp.n_threads = cp.n_threads_batch = cpus > 16 ? 8 : cpus > 1 ? (int)(cpus / 2) : 1;
    h->ctx = llama_init_from_model(h->model, cp);
    if (!h->ctx || llama_pooling_type(h->ctx) == LLAMA_POOLING_TYPE_NONE) {
        if (h->ctx) llama_free(h->ctx);
        llama_model_free(h->model);
        free(h);
        set_err(err, errlen, "this model file does not give one vector per text");
        return NULL;
    }
    return h;
}

/* The first `dim` numbers of the vector of `text`. Returns 0 on success. */
int bribey_embed(void *hp, const char *text, float *out, int dim) {
    bribey_embed_h *h = (bribey_embed_h *)hp;
    const struct llama_vocab *vocab = llama_model_get_vocab(h->model);
    if (dim > llama_model_n_embd_out(h->model)) return 1;
    int len = (int)strlen(text), cap = len + 8;
    llama_token *toks = malloc(sizeof *toks * (size_t)cap);
    if (!toks) return 1;
    /* File text is never read as special tokens. */
    int n = llama_tokenize(vocab, text, len, toks, cap, true, false);
    if (n > BRIBEY_EMBED_CTX) n = BRIBEY_EMBED_CTX;
    int rc = 1;
    if (n > 0) {
        llama_memory_clear(llama_get_memory(h->ctx), true);
        if (llama_decode(h->ctx, llama_batch_get_one(toks, n)) == 0) {
            const float *v = llama_get_embeddings_seq(h->ctx, 0);
            if (v) { memcpy(out, v, sizeof *out * (size_t)dim); rc = 0; }
        }
    }
    free(toks);
    return rc;
}
