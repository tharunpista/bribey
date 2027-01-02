/* The C++ half of the local runtime: llama.cpp's Jinja chat templates, reply parsing and the fit of a model to free
 * GPU memory all live in libllama-common. Every entry point is C and no exception crosses it. */
#include <algorithm>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <new>
#include <string>
#include <vector>
#include "chat.h"
#include "fit.h"
#include "log.h"

#define API extern "C" __attribute__((visibility("default")))

static void fail(char *err, int n, const char *msg) {
    if (err && n > 0) snprintf(err, (size_t)n, "%s", msg);
}

/* NULL when the file carries no template of its own: llama.cpp would otherwise guess ChatML. */
API void *bribey_tmpl(const struct llama_model *model) {
    try {
        common_log_pause(common_log_main()); /* its lines would draw over the full-screen interface */
        if (!llama_model_chat_template(model, nullptr)) return nullptr;
        auto t = common_chat_templates_init(model, "");
        return common_chat_templates_was_explicit(t.get()) ? t.release() : nullptr;
    } catch (...) { return nullptr; }
}

API void bribey_tmpl_free(void *t) { common_chat_templates_free((common_chat_templates *)t); }

API void *bribey_render(void *t, const struct llama_vocab *vocab, int n, const char **roles, const char **contents,
                        int thinking, char *err, int errlen) {
    try {
        common_chat_templates_inputs in;
        std::string system;
        for (int i = 0; i < n; i++) {
            common_chat_msg m;
            m.role = roles[i];
            m.content = contents[i];
            /* Many templates accept one system message only. */
            if (m.role == "system" && !in.messages.empty() && in.messages.back().role == "system")
                in.messages.back().content += "\n\n" + m.content;
            else
                in.messages.push_back(m);
        }
        in.add_bos = llama_vocab_get_add_bos(vocab);
        in.add_eos = llama_vocab_get_add_eos(vocab);
        in.enable_thinking = thinking != 0;
        in.reasoning_format = COMMON_REASONING_FORMAT_DEEPSEEK;
        return new common_chat_params(common_chat_templates_apply((common_chat_templates *)t, in));
    } catch (const std::exception &e) {
        fail(err, errlen, (std::string("the model's chat template failed: ") + e.what()).c_str());
    } catch (...) { fail(err, errlen, "the model's chat template failed"); }
    return nullptr;
}

API int bribey_parts(const void *p) { return (int)((const common_chat_params *)p)->prompt.parts.size(); }

API const char *bribey_part(const void *p, int i, int *is_input) {
    const auto &part = ((const common_chat_params *)p)->prompt.parts[(size_t)i];
    *is_input = part.is_input();
    return part.text.c_str();
}

/* A special token the reply parser needs to see, such as a think tag. */
API int bribey_preserved(const void *p, const char *piece) {
    const auto &v = ((const common_chat_params *)p)->preserved_tokens;
    return std::find(v.begin(), v.end(), piece) != v.end();
}

/* The length of `text` without a trailing stop word, or -1 when it ends in none. */
API long bribey_stop_at(const void *p, const char *text, size_t len) {
    for (const auto &s : ((const common_chat_params *)p)->additional_stops)
        if (!s.empty() && len >= s.size() && memcmp(text + len - s.size(), s.data(), s.size()) == 0)
            return (long)(len - s.size());
    return -1;
}

/* The reply as generated, with each piece's token: some parsers match tags by token, not by text. */
API void *bribey_reply_new(void) { return new (std::nothrow) common_chat_input(); }
API void bribey_reply_push(void *r, const char *piece, llama_token token) {
    try { ((common_chat_input *)r)->append(piece, token); } catch (...) {}
}
API void bribey_reply_free(void *r) { delete (common_chat_input *)r; }

/* The answer without its reasoning, malloc'd; `len` bytes of the reply count (a stop word is past them). Reasoning cut off before an answer gives an empty string. */
API char *bribey_answer(const void *p, void *reply, size_t len) {
    const auto &params = *(const common_chat_params *)p;
    auto &input = *(common_chat_input *)reply;
    input.truncate(len);
    std::string text = input.text;
    bool parsed = false;
    for (bool partial : {false, true}) {
        try {
            common_chat_parser_params pp(params);
            pp.parser = params.parser; /* the constructor leaves it empty */
            text = common_chat_parse(input, partial, pp).content;
            parsed = true;
            break;
        } catch (...) {}
    }
    /* Unparsed replies must still not leak reasoning. A parsed one is left alone: a file it writes may hold these tags. */
    if (!parsed) {
        size_t end = text.rfind("</think>");
        if (end != std::string::npos) text.erase(0, end + 8);
        else if (text.find("<think>") != std::string::npos) text.erase(text.find("<think>"));
    }
    /* The prompt's own empty think block, repeated by the model. Only a leading one: later text may quote the tags. */
    size_t start = text.find_first_not_of(" \n");
    if (start != std::string::npos && text.compare(start, 7, "<think>") == 0 && text.find("</think>") != std::string::npos)
        text.erase(0, text.find("</think>") + 8);
    return strdup(text.c_str());
}

API void bribey_render_free(void *p) { delete (common_chat_params *)p; }

/* Sets the GPU layers and tensor placement so the model fits in free VRAM with 1 GiB to spare, at the context asked for.
 * The buffers outlive the call because the load reads them; calls are serialised by the Rust cache lock. */
API int bribey_fit(const char *path, struct llama_model_params *mp, struct llama_context_params *cp) {
    try {
        common_log_pause(common_log_main()); /* its lines would draw over the full-screen interface */
        static std::vector<float> split;
        static std::vector<llama_model_tensor_buft_override> overrides;
        static std::vector<size_t> margins;
        split.assign(llama_max_devices(), 0.0f);
        overrides.assign(llama_max_tensor_buft_overrides(), {nullptr, nullptr});
        margins.assign(llama_max_devices(), (size_t)1024 * 1024 * 1024);
        mp->tensor_split = split.data();
        mp->tensor_buft_overrides = overrides.data();
        auto status = common_fit_params({path}, mp, cp, split.data(), overrides.data(), margins.data(), (uint32_t)cp->n_ctx,
                                        nullptr, false, GGML_LOG_LEVEL_ERROR);
        if (status == COMMON_PARAMS_FIT_STATUS_ERROR || common_fit_refuses_load()) return 1;
        return overrides[0].pattern ? 2 : 0; /* 2: some weights stay in system memory */
    } catch (...) { return 1; }
}
