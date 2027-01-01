/* Bribey's in-process speech-to-text: an ASR GGUF plus its mmproj, run through llama.cpp's libmtmd on the CPU.
 * The caller owns every buffer it passes in and must not use one handle from two threads at once. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include "llama.h"
#include "mtmd.h"
#include "mtmd-helper.h"

#define ASR_N_CTX 4096
#define ASR_N_BATCH 2048
#define ASR_MAX_NEW 1024

void bribey_backend_init(void); /* bribey_llama.c */

typedef struct {
    struct llama_model *model;
    struct llama_context *ctx;
    mtmd_context *mtmd;
    const struct llama_vocab *vocab;
} bribey_asr_h;

static void quiet(enum ggml_log_level level, const char *text, void *user) {
    (void)level; (void)text; (void)user;
}

static void set_err(char *err, int n, const char *msg) {
    if (err && n > 0) snprintf(err, (size_t)n, "%s", msg);
}

static void asr_free(bribey_asr_h *h) {
    if (h->mtmd) mtmd_free(h->mtmd);
    if (h->ctx) llama_free(h->ctx);
    if (h->model) llama_model_free(h->model);
    free(h);
}

void *bribey_asr_load(const char *text_gguf, const char *mmproj_gguf, char *err, int errlen) {
    bribey_backend_init();
    mtmd_helper_log_set(quiet, NULL); /* stderr would draw over the full-screen interface */
    bribey_asr_h *h = calloc(1, sizeof *h);
    if (!h) { set_err(err, errlen, "out of memory"); return NULL; }

    /* CPU only: the chat model keeps the GPU. */
    static ggml_backend_dev_t no_gpu[] = { NULL };
    struct llama_model_params mp = llama_model_default_params();
    mp.n_gpu_layers = 0;
    mp.devices = no_gpu;
    h->model = llama_model_load_from_file(text_gguf, mp);
    if (!h->model) { set_err(err, errlen, "could not load the speech model GGUF"); asr_free(h); return NULL; }

    long cpus = sysconf(_SC_NPROCESSORS_ONLN);
    int threads = cpus > 16 ? 8 : cpus > 1 ? (int)(cpus / 2) : 1;
    struct llama_context_params cp = llama_context_default_params();
    cp.n_ctx = ASR_N_CTX;
    cp.n_batch = ASR_N_BATCH;
    cp.n_threads = threads;
    cp.n_threads_batch = threads;
    h->ctx = llama_init_from_model(h->model, cp);
    if (!h->ctx) { set_err(err, errlen, "could not create the speech model context"); asr_free(h); return NULL; }

    struct mtmd_context_params xp = mtmd_context_params_default();
    xp.use_gpu = false;
    xp.print_timings = false;
    xp.n_threads = threads;
    h->mtmd = mtmd_init_from_file(mmproj_gguf, h->model, xp);
    if (!h->mtmd) { set_err(err, errlen, "could not load the speech mmproj GGUF"); asr_free(h); return NULL; }
    if (!mtmd_support_audio(h->mtmd) || mtmd_get_audio_sample_rate(h->mtmd) != 16000) {
        set_err(err, errlen, "this mmproj does not take 16 kHz audio");
        asr_free(h);
        return NULL;
    }
    h->vocab = llama_model_get_vocab(h->model);
    return h;
}

/* Returns 0 on success. out receives the raw model reply ("language X<asr_text>transcript"). */
int bribey_asr_transcribe(void *hp, const float *pcm, size_t n, char *out, int outlen, char *err, int errlen) {
    bribey_asr_h *h = hp;
    if (!h || !pcm || n == 0 || outlen <= 0) { set_err(err, errlen, "no model or no audio"); return 1; }
    out[0] = 0;

    /* Qwen3-ASR's ChatML turn: empty system (context), audio-only user. mtmd adds the audio start/end tokens. */
    char prompt[256];
    snprintf(prompt, sizeof prompt,
             "<|im_start|>system\n<|im_end|>\n<|im_start|>user\n%s<|im_end|>\n<|im_start|>assistant\n",
             mtmd_default_marker());
    mtmd_input_text text = { prompt, strlen(prompt), true, true };

    int rc = 1;
    mtmd_bitmap *audio = mtmd_bitmap_init_from_audio(n, pcm);
    mtmd_input_chunks *chunks = mtmd_input_chunks_init();
    struct llama_sampler *smpl = llama_sampler_init_greedy();
    struct llama_batch batch = llama_batch_init(1, 0, 1);
    llama_pos n_past = 0;
    size_t olen = 0;

    const mtmd_bitmap *bitmaps[] = { audio };
    if (!audio || !chunks || mtmd_tokenize(h->mtmd, chunks, &text, bitmaps, 1) != 0) {
        set_err(err, errlen, "could not prepare the audio");
        goto done;
    }
    if (mtmd_helper_get_n_tokens(chunks) + ASR_MAX_NEW > ASR_N_CTX) {
        set_err(err, errlen, "the recording is too long; speak in shorter pieces");
        goto done;
    }
    llama_memory_clear(llama_get_memory(h->ctx), true);
    if (mtmd_helper_eval_chunks(h->mtmd, h->ctx, chunks, 0, 0, ASR_N_BATCH, true, &n_past) != 0) {
        set_err(err, errlen, "the speech model failed to read the audio");
        goto done;
    }

    for (int i = 0; i < ASR_MAX_NEW; i++) {
        llama_token t = llama_sampler_sample(smpl, h->ctx, -1);
        if (llama_vocab_is_eog(h->vocab, t)) { rc = 0; goto done; }
        char piece[256];
        /* special = true keeps the <asr_text> separator. */
        int pl = llama_token_to_piece(h->vocab, t, piece, (int)sizeof piece, 0, true);
        if (pl < 0 || olen + (size_t)pl + 1 > (size_t)outlen) {
            set_err(err, errlen, "the transcript does not fit the buffer");
            goto done;
        }
        memcpy(out + olen, piece, (size_t)pl);
        olen += (size_t)pl;
        out[olen] = 0;

        batch.n_tokens = 1;
        batch.token[0] = t;
        batch.pos[0] = n_past++;
        batch.n_seq_id[0] = 1;
        batch.seq_id[0][0] = 0;
        batch.logits[0] = 1;
        if (llama_decode(h->ctx, batch) != 0) { set_err(err, errlen, "the speech model failed while decoding"); goto done; }
    }
    set_err(err, errlen, "the speech model did not finish the transcript");

done:
    llama_batch_free(batch);
    llama_sampler_free(smpl);
    if (chunks) mtmd_input_chunks_free(chunks);
    if (audio) mtmd_bitmap_free(audio);
    return rc;
}
