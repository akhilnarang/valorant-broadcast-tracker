/* What vbt needs of FFmpeg: decode one picture at a time, and scale parts of a picture to RGB. It is
   C so that the compiler checks the fields of FFmpeg's structures against its headers. */
#include <libavcodec/avcodec.h>
#include <libswscale/swscale.h>

struct decoder {
    AVCodecContext *codec;
    AVPacket *packet;
    struct SwsContext *scaler;
};

void decoder_free(struct decoder *d) {
    sws_freeContext(d->scaler);
    av_packet_free(&d->packet);
    avcodec_free_context(&d->codec);
    av_free(d);
}

struct decoder *decoder_new(void) {
    struct decoder *d = av_mallocz(sizeof *d);
    if (!d)
        return NULL;
    av_log_set_level(AV_LOG_ERROR);
    d->packet = av_packet_alloc();
    d->codec = avcodec_alloc_context3(avcodec_find_decoder(AV_CODEC_ID_H264));
    if (d->packet && d->codec) {
        /* By default the decoder shows pictures by itself where the stream does not say how far
           they are reordered, and then drops the ones that should have come before. 16 is the most
           that H.264 allows. */
        d->codec->has_b_frames = 16;
        if (avcodec_open2(d->codec, NULL, NULL) == 0)
            return d;
    }
    decoder_free(d);
    return NULL;
}

static void send(struct decoder *d, const uint8_t *data, int size) {
    if (av_new_packet(d->packet, size) < 0)
        return;
    memcpy(d->packet->data, data, size);
    avcodec_send_packet(d->codec, d->packet);
    av_packet_unref(d->packet);
}

/* Decodes one access unit and returns its picture, or NULL if it has none to show. */
AVFrame *decoder_decode(struct decoder *d, const uint8_t *data, int size) {
    /* The end of a sequence makes the decoder show the picture that it holds back. It keeps its
       references, unlike when it is flushed. It follows every picture: when it followed only some,
       the decoder took later pictures for late ones and dropped them. */
    static const uint8_t end[] = {0, 0, 1, 10};
    AVFrame *picture = NULL, *next;
    send(d, data, size);
    /* The slices of a damaged unit can become several pictures. One that stayed behind would come
       out in place of the next unit's. */
    while ((next = av_frame_alloc())) {
        send(d, end, sizeof end);
        if (avcodec_receive_frame(d->codec, next) < 0)
            break;
        av_frame_free(&picture);
        picture = next;
        /* Until now it showed only pictures that it knows to be whole. In a stream with recovery
           points in place of keyframes it knows that only of the pictures at those points, so from
           here on it shows every picture. */
        d->codec->flags |= AV_CODEC_FLAG_OUTPUT_CORRUPT;
    }
    av_frame_free(&next);
    return picture;
}

/* The image's memory is the caller's. */
static void keep(void *opaque, uint8_t *data) {
    (void)opaque;
    (void)data;
}

/* Scales a picture to width x height and writes `count` rows of that, from `row` on, to their place in
   the RGB24 image `rgb`. */
int decoder_scale(struct decoder *d, const AVFrame *picture, uint8_t *rgb, int width, int height,
                  int row, int count) {
    int error = AVERROR(ENOMEM);
    AVFrame *image = av_frame_alloc();
    d->scaler = sws_getCachedContext(d->scaler, picture->width, picture->height, picture->format,
                                     width, height, AV_PIX_FMT_RGB24, SWS_FAST_BILINEAR, NULL, NULL, NULL);
    if (image)
        image->buf[0] = av_buffer_create(rgb, 3 * width * height, keep, NULL, 0);
    if (d->scaler && image && image->buf[0]) {
        sws_setColorspaceDetails(d->scaler, sws_getCoefficients(picture->colorspace),
                                 picture->color_range == AVCOL_RANGE_JPEG,
                                 sws_getCoefficients(AVCOL_SPC_RGB), 1, 0, 1 << 16, 1 << 16);
        image->data[0] = rgb;
        image->linesize[0] = 3 * width;
        error = sws_frame_start(d->scaler, image, picture);
        if (error >= 0)
            error = sws_send_slice(d->scaler, 0, picture->height);
        if (error >= 0)
            error = sws_receive_slice(d->scaler, row, count);
        sws_frame_end(d->scaler);
    }
    av_frame_free(&image);
    return error;
}
