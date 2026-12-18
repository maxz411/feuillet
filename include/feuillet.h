#pragma once
#include <stddef.h>
#include <stdint.h>
typedef struct FeuilletDocument FeuilletDocument;
typedef struct FeuilletSnapshot FeuilletSnapshot;
// Input is copied. Use each document serially. Release each returned handle once.
// Null handles return zero or null. Releasing a null handle is a no-op.
FeuilletDocument *feuillet_open(const uint8_t *bytes, size_t length);
void feuillet_close(FeuilletDocument *document);
size_t feuillet_count(const FeuilletDocument *document);
// Displayed size in PDF points after rotation. Invalid page or handle returns {0,0}.
typedef struct { double width, height; } FeuilletSize;
FeuilletSize feuillet_page_size(const FeuilletDocument *document, size_t page);
// Zero-based page, top-left origin. Coordinates are fractions in [0,1].
// The pixels remain valid until the snapshot is released, even after close.
FeuilletSnapshot *feuillet_snapshot(const FeuilletDocument *document, size_t page,
    double left, double top, double right, double bottom, uint16_t longest_edge);
uint16_t feuillet_width(const FeuilletSnapshot *image);
uint16_t feuillet_height(const FeuilletSnapshot *image);
const uint8_t *feuillet_rgba(const FeuilletSnapshot *image);
void feuillet_release(FeuilletSnapshot *image);
