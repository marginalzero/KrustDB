/* A C program built separately against libkrustdb. It exits non-zero with
   the failing line when a check fails, and prints "ok" otherwise. */
#define _POSIX_C_SOURCE 200809L
#include "krustdb.h"
#ifndef _WIN32
#include "vfs_fixture.h"
#endif
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CHECK(c) do { if (!(c)) { fprintf(stderr, "check failed at line %d: %s\n", __LINE__, #c); exit(1); } } while (0)

static void expect_long(K r, J value) {
    CHECK(r && r->t == -KJ && r->j == value);
    r0(r);
}

#ifndef _WIN32
static char next_prefix[32];
static const char *slot_prefix(void) { return next_prefix; }

static void check_vfs_capacity(void) {
    /* The fixture already occupies one slot. */
    static krustdb_vfs slots[256];
    for (int i = 0; i < 256; ++i) {
        snprintf(next_prefix, sizeof next_prefix, "slot%d://", i);
        slots[i].prefix = slot_prefix;
        CHECK(vfsRegister(&slots[i]) == 0);
        CHECK(vfsS(next_prefix) == (i < 255 ? &slots[i] : NULL));
    }
    CHECK(vfsRegister(&fixture) == -1);
    CHECK(vfsS("fixture://root/x") == &fixture);
    CHECK(vfsS("slot0://x") == &slots[0]);
    CHECK(vfsS("slot254://x") == &slots[254]);
}
#endif

static void check_frame_errors(void) {
    const G raw[] = {1, 2, 0, 0, 14, 0, 0, 0, 128, 'f', 'a', 'i', 'l', 0};
    K bytes = ktn(KG, sizeof raw);
    memcpy(kG(bytes), raw, sizeof raw);
    K alias = r1(bytes);
    CHECK(okx(alias) == 1);
    K answer = d9(bytes);
    CHECK(answer && answer->t == -128 && !strcmp(answer->s, "fail"));
    r0(answer);
    CHECK(bytes->r == 1 && !memcmp(kG(bytes), raw, sizeof raw));
    r0(alias);
    kG(bytes)[4]--;
    CHECK(d9(bytes) == NULL && okx(bytes) == 0);
    K err = ee(NULL);
    CHECK(err && err->t == -128 && !strcmp(err->s, "length"));
    r0(err);
    CHECK(bytes->r == 0);
    r0(bytes);
    CHECK(!okx(NULL) && d9(NULL) == NULL);
    err = ee(NULL);
    CHECK(err && err->t == -128 && !strcmp(err->s, "type"));
    r0(err);
}

/* The descriptive spellings must work alongside the k.h API. */
static void check_descriptive_names(void) {
    J value = 21;
    K numbers = krustdb_new_vector(KJ, 0);
    K result = krustdb_append_atom(&numbers, &value);
    CHECK(result == numbers && numbers->n == 1 && kJ(numbers)[0] == value);
    K original = krustdb_retain(numbers);
    result = krustdb_append_vector(&numbers, numbers);
    CHECK(result == numbers && original->n == 1 && numbers->n == 2);
    krustdb_release(original);
    expect_long(krustdb_evaluate(0, "sum", numbers, (K)0), 42);

    K symbols = krustdb_new_vector(KS, 0);
    S symbol = krustdb_intern_symbol("IBM");
    result = krustdb_append_symbol(&symbols, symbol);
    CHECK(result == symbols && kS(symbols)[0] == ss("IBM"));
    K mixed = krustdb_new_list(0);
    result = krustdb_append_object(&mixed, symbols);
    CHECK(result == mixed && mixed->n == 1 && kK(mixed)[0] == symbols && symbols->r == 0);
    krustdb_release(mixed);
}

static K native_add(K a, K b) {
    return kj(a->j+b->j);
}

int main(int argc, char **argv) {
#ifndef _WIN32
    CHECK(vfsRegister(&fixture)==0 && vfsRegister(&fixture)==-1);
    CHECK(vfsS("fixture://root/x")==&fixture && !vfsS("unknown://root/x"));
    K virtual_bytes=k(0,"read1 `:fixture://root/x",(K)0);
    CHECK(virtual_bytes && virtual_bytes->t==KG && virtual_bytes->n==4 && kG(virtual_bytes)[3]==255);
    r0(virtual_bytes);
    int before_map = fixture_fstat_calls;
    K invalid_object = k(0,"get `:fixture://root/x",(K)0);
    CHECK(invalid_object && invalid_object->t==-128 && fixture_fstat_calls==before_map);
    r0(invalid_object);
#endif
    CHECK(setm(1)==0 && setm(0)==1);
    m9();
    K before = m4(0);
    CHECK(before && before->t == KJ && before->n == 3);
    J live = kJ(before)[0];
    r0(before);
    K large = ktn(KJ,1000);
    K after = m4(0);
    CHECK(kJ(after)[0] >= live + (J)(1000*sizeof(J)) && kJ(after)[2] >= kJ(after)[1]);
    r0(after); r0(large); m9();
    ss("c-heap-statistics");
    K symbol_stats = m4(1);
    CHECK(symbol_stats->t == KJ && symbol_stats->n==2 && kJ(symbol_stats)[0]>0 && kJ(symbol_stats)[1]>=18);
    S sym = ss("c-heap-statistics-after");
    CHECK(sym == ss("c-heap-statistics-after"));
    K next_stats = m4(1);
    CHECK(kJ(next_stats)[0] == kJ(symbol_stats)[0]+1);
    CHECK(kJ(next_stats)[1] == kJ(symbol_stats)[1]+(J)sizeof("c-heap-statistics-after"));
    r0(next_stats);
    r0(symbol_stats);
    K ssl = sslInfo((K)0);
    CHECK(ssl && ssl->t == XD && kK(ssl)[0]->n == 8);
    CHECK(strcmp(kS(kK(ssl)[0])[0],"SSLEAY_VERSION")==0);
    CHECK(strcmp(kS(kK(ssl)[1])[0],"rustls")==0);
    expect_long(k(0,"ordpool:100 200 300; first `ordpool!1 2",(K)0),1);
    K ords = k(0,"`ordpool!2 0",(K)0);
    CHECK(ords && ords->t == KJ && ords->n == 2 && kJ(ords)[0] == 2 && kJ(ords)[1] == 0);
    r0(ords);
    K nested = k(0,"([]child:([]a:1 2;b:3 4))",(K)0);
    CHECK(nested && nested->t == XT);
    K encoded_nested = b9(1,nested);
    CHECK(encoded_nested && encoded_nested->t == KG);
    K decoded_nested = d9(encoded_nested);
    CHECK(decoded_nested && decoded_nested->t == XT);
    expect_long(k(0,"{sum (x`child)`b}",decoded_nested,(K)0),7);
    r0(encoded_nested); r0(nested);
    K reported = k(0,"-26!()", (K)0);
    CHECK(reported && reported->t == XD && kK(reported)[0]->n == kK(ssl)[0]->n);
    r0(reported); r0(ssl);
    K native = dl((void *)native_add, 2);
    CHECK(native && native->t == 112);
    K arguments = knk(2,kj(30),kj(12));
    expect_long(dot(native,arguments),42);
    r0(arguments);
    expect_long(k(0,"{x[20;22]}",r1(native),(K)0),42);
    r0(native);
    CHECK(argc == 2);
    int port = atoi(argv[1]);
    check_descriptive_names();
    check_frame_errors();
#ifndef _WIN32
    CHECK(setenv("KX_SSL_CA_CERT_FILE","/dev/null/krustdb-missing-ca",1)==0);
    CHECK(khpunc("127.0.0.1",port,"",2000,2)==-3);
    K ssl_error = ee(sslInfo((K)0));
    CHECK(ssl_error && ssl_error->t == -128 && strstr(ssl_error->s,"TLS client configuration"));
    r0(ssl_error);
#endif

    K longs = ktn(KJ,0);
    for (J i=0; i<100; ++i) { K appended = ja(&longs,&i); CHECK(appended == longs); }
    K alias = r1(longs);
    K result = jv(&longs,longs);
    CHECK(result == longs && longs->n == 200 && alias->n == 100 && kJ(longs)[199] == 99);
    r0(alias); r0(longs);
    K list = ktn(0,0);
    K item = kj(42);
    jk(&list,item);
    jv(&list,list);
    CHECK(list->n == 2 && kK(list)[0] == kK(list)[1] && item->r == 1);
    r0(list);
    K symbols = ktn(KS,0);
    js(&symbols,ss("xyz"));
    CHECK(kS(symbols)[0] == ss("xyz"));
    r0(symbols);

    CHECK(krustdb_date_to_ymd(krustdb_date_from_ymd(2000,1,1)) == 20000101);
    CHECK(ymd(2000,1,1)==0 && dj(-1)==19991231 && dj(ymd(2024,2,29))==20240229);
    CHECK(ymd(2023,2,29)==(-2147483647-1));
    K squeezed = vk(knk(2,kj(12),kj(13)));
    CHECK(squeezed && squeezed->t==KJ);
    expect_long(vi(squeezed,1),13);
    r0(squeezed);
    K plain = k(0,"([]keycol:1 2;price:2 4)",(K)0);
    K keyed = knt(1,plain);
    CHECK(plain->t==XT && keyed && keyed->t==XD);
    K flattened = ktd(keyed);
    CHECK(flattened && flattened->t==XT);
    r0(plain);r0(flattened);

    K scalar = kj(42);
    K encoded = b9(3,scalar);
    CHECK(okx(encoded)==1);
    kG(encoded)[2]=1;
    CHECK(okx(encoded)==0);
    kG(encoded)[2] = 0;
    kG(encoded)[1] = 3;
    CHECK(krustdb_validate_ipc_frame(encoded) == 0);
    CHECK(d9(encoded) == NULL);
    K invalid_frame = ee(NULL);
    CHECK(invalid_frame->t == -128 && strcmp(invalid_frame->s, "type") == 0);
    r0(invalid_frame);
    r0(encoded);
    r0(scalar);

    /* Local evaluation in the embedded engine. */
    K r = k(0, "trade:([]sym:`A`B`A;px:10 20 30;qty:2 3 4)", (K)0);
    CHECK(r && r->t == XT);
    r0(r);
    expect_long(k(0, "exec sum px*qty from trade where sym=`A", (K)0), 140);

    /* A q error is an object of type -128; the next call still works. */
    r = k(0, "1+`a", (K)0);
    CHECK(r && r->t == -128 && strcmp(r->s, "type") == 0);
    r0(r);
    r = k(0, "{x+y}", kj(1), kj(2), kj(3), (K)0);
    CHECK(r && r->t == -128 && strcmp(r->s, "rank") == 0);
    r0(r);
    expect_long(k(0, "{x+y}", kj(2), kj(3), (K)0), 5);

    /* dot borrows its arguments. */
    K sum = k(0, "sum", (K)0);
    K v = ktn(KJ, 3);
    kJ(v)[0] = 1; kJ(v)[1] = 2; kJ(v)[2] = 3;
    K args = ktn(0, 1);
    kK(args)[0] = v;
    expect_long(dot(sum, args), 6);
    CHECK(kJ(kK(args)[0])[2] == 3);
    r0(args);
    r0(sum);

    /* A retained child outlives its parent. */
    K parent = ktn(0, 1);
    kK(parent)[0] = kj(7);
    K child = r1(kK(parent)[0]);
    r0(parent);
    CHECK(child->j == 7);
    r0(child);

    /* A table built in C is a table to the engine. */
    K names = ktn(KS, 2);
    kS(names)[0] = ss("sym");
    kS(names)[1] = ss("px");
    K syms = ktn(KS, 2);
    kS(syms)[0] = ss("A");
    kS(syms)[1] = ss("B");
    K px = ktn(KJ, 2);
    kJ(px)[0] = 5; kJ(px)[1] = 6;
    K columns = ktn(0, 2);
    kK(columns)[0] = syms;
    kK(columns)[1] = px;
    K table = xT(xD(names, columns));
    expect_long(k(0, "{exec sum px from x where sym=`B}", table, (K)0), 6);

    /* GUIDs: an atom keeps its count of 1 and sixteen bytes at kU; vectors
       hold sixteen bytes per item. Every path goes C -> engine -> C. */
    U a = {{0x0a, 0x36, 0x90, 0x37, 0x75, 0xd3, 0xb2, 0x4d, 0x67, 0x21, 0x5a, 0x1d, 0x44, 0xd4, 0xbe, 0xd5}};
    U b = {{0xff, 0xee, 0xdd, 0xcc, 0xbb, 0xaa, 0x99, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x00}};
    K ga = ku(a);
    CHECK(ga->t == -UU && ga->n == 1 && memcmp(kU(ga)[0].g, a.g, 16) == 0);
    K kept = r1(ga);
    r = k(0, "{x}", ga, (K)0);
    CHECK(r && r->t == -UU && r->n == 1 && memcmp(kU(r)[0].g, a.g, 16) == 0);
    r0(r);
    CHECK(kept->r == 0 && memcmp(kU(kept)[0].g, a.g, 16) == 0);
    r = k(0, "\"G\"$\"0a369037-75d3-b24d-6721-5a1d44d4bed5\"", (K)0);
    CHECK(r && r->t == -UU && memcmp(kU(r)[0].g, a.g, 16) == 0);
    r0(r);
    r = k(0, "{x~\"G\"$\"0a369037-75d3-b24d-6721-5a1d44d4bed5\"}", kept, (K)0);
    CHECK(r && r->t == -KB && r->g == 1);
    r0(r);
    K gv = ktn(UU, 2);
    CHECK(gv->n == 2);
    kU(gv)[0] = a; kU(gv)[1] = b;
    r = k(0, "{reverse x}", gv, (K)0);
    CHECK(r && r->t == UU && r->n == 2 && memcmp(kU(r)[0].g, b.g, 16) == 0 && memcmp(kU(r)[1].g, a.g, 16) == 0);
    r0(r);
    r = k(0, "{x}", ktn(UU, 0), (K)0);
    CHECK(r && r->t == UU && r->n == 0);
    r0(r);
    r = k(0, "([]g:2#\"G\"$\"0a369037-75d3-b24d-6721-5a1d44d4bed5\";v:1 2)", (K)0);
    CHECK(r && r->t == XT);
    K column = kK(kK(r->k)[1])[0];
    CHECK(column->t == UU && column->n == 2 && memcmp(kU(column)[1].g, a.g, 16) == 0);
    expect_long(k(0, "{count x}", r, (K)0), 2);

    /* Character vectors are length-delimited raw bytes, including embedded NUL. */
    char octets[] = { (char)0x80, 0, (char)0xff, 'x' };
    K bytes3 = kpn(octets, 3);
    CHECK(bytes3 && bytes3->t == KC && bytes3->n == 3);
    CHECK(memcmp(kC(bytes3), octets, 3) == 0);
    octets[0] = 0;
    CHECK(kC(bytes3)[0] == 0x80 && kC(bytes3)[2] == 0xff);
    r0(bytes3);

    /* Non-ASCII byte-exact symbols through sn, ks, and table column schemas
       survive C -> engine -> C, indexing, and b9/d9 serialization. */
    const char b80[1] = { (char)0x80 };
    const char bff[1] = { (char)0xff };
    S s80 = sn((S)b80, 1);
    S sff = sn((S)bff, 1);
    CHECK(s80 != sff);
    CHECK((unsigned char)s80[0] == 0x80 && s80[1] == '\0');
    CHECK((unsigned char)sff[0] == 0xff && sff[1] == '\0');
    K sv = ktn(KS, 2);
    kS(sv)[0] = s80;
    kS(sv)[1] = sff;
    expect_long(k(0, "{count distinct x}", r1(sv), (K)0), 2);
    r = k(0, "{x}", sv, (K)0);
    CHECK(r && r->t == KS && r->n == 2);
    CHECK((unsigned char)kS(r)[0][0] == 0x80 && kS(r)[0][1] == '\0');
    CHECK((unsigned char)kS(r)[1][0] == 0xff && kS(r)[1][1] == '\0');
    r0(r);

    /* Single-column table with byte 0x80 preserves its column name (not EF BF BD). */
    K one_names = ktn(KS, 1);
    kS(one_names)[0] = s80;
    K one_col = ktn(KJ, 2);
    kJ(one_col)[0] = 10; kJ(one_col)[1] = 20;
    K one_cols = ktn(0, 1);
    kK(one_cols)[0] = one_col;
    K one_table = xT(xD(one_names, one_cols));
    r = k(0, "{cols x}", r1(one_table), (K)0);
    CHECK(r && r->t == KS && r->n == 1);
    CHECK((unsigned char)kS(r)[0][0] == 0x80 && kS(r)[0][1] == '\0');
    r0(r);
    r = k(0, "{x}", one_table, (K)0);
    CHECK(r && r->t == XT);
    K one_rt_names = kK(r->k)[0];
    CHECK(one_rt_names->t == KS && one_rt_names->n == 1);
    CHECK((unsigned char)kS(one_rt_names)[0][0] == 0x80 && kS(one_rt_names)[0][1] == '\0');
    r0(r);

    /* Two-column table with distinct 0x80 and 0xff column names stays distinct
       and preserves both names and column values across engine, b9/d9, and IPC. */
    K raw_names = ktn(KS, 2);
    kS(raw_names)[0] = s80;
    kS(raw_names)[1] = sff;
    K col80 = ktn(KJ, 2);
    kJ(col80)[0] = 10; kJ(col80)[1] = 20;
    K colff = ktn(KJ, 2);
    kJ(colff)[0] = 30; kJ(colff)[1] = 40;
    K raw_cols = ktn(0, 2);
    kK(raw_cols)[0] = col80;
    kK(raw_cols)[1] = colff;
    K raw_table = xT(xD(raw_names, raw_cols));
    r = k(0, "{cols x}", r1(raw_table), (K)0);
    CHECK(r && r->t == KS && r->n == 2);
    CHECK((unsigned char)kS(r)[0][0] == 0x80 && kS(r)[0][1] == '\0');
    CHECK((unsigned char)kS(r)[1][0] == 0xff && kS(r)[1][1] == '\0');
    r0(r);
    expect_long(k(0, "{sum x y}", r1(raw_table), ks(s80), (K)0), 30);
    expect_long(k(0, "{sum x y}", r1(raw_table), ks(sff), (K)0), 70);
    K raw_bytes = b9(3, raw_table);
    r0(raw_table);
    CHECK(raw_bytes && raw_bytes->t == KG);
    K raw_decoded = d9(raw_bytes);
    r0(raw_bytes);
    CHECK(raw_decoded && raw_decoded->t == XT);
    K dec_names = kK(raw_decoded->k)[0];
    CHECK(dec_names->t == KS && dec_names->n == 2);
    CHECK((unsigned char)kS(dec_names)[0][0] == 0x80 && kS(dec_names)[0][1] == '\0');
    CHECK((unsigned char)kS(dec_names)[1][0] == 0xff && kS(dec_names)[1][1] == '\0');
    r0(raw_decoded);

    K mixed = knk(3, kg(128), kh(-37), kf(0.25));
    CHECK(mixed->n == 3 && kK(mixed)[1]->h == -37 && kK(mixed)[2]->f == 0.25);
    r0(mixed);
    K ts = ktj(-12, 123);
    CHECK(b9(0, ts) == NULL);
    K failure = ee(NULL);
    CHECK(failure->t == -128 && strcmp(failure->s,"type") == 0);
    r0(failure);
    r0(ts);
    unsigned char frame[17] = {0,0,0,0,0,0,0,17,0xf9,0,0,0,0,0,0,0,42};
    K wire = ktn(KG,17);
    memcpy(kG(wire),frame,17);
    expect_long(d9(wire),42);
    r0(wire);
    /* Serialization round trip. */
    K input = kj(42);
    K bytes = b9(3, input);
    r0(input);
    CHECK(bytes->t == KG && bytes->n == 17 && kG(bytes)[8] == 0xf9);
    expect_long(d9(bytes), 42);
    r0(bytes);

    K repeated = ktn(KG, 8192);
    memset(kG(repeated), 42, repeated->n);
    K compressed = b9(11, repeated);
    CHECK(compressed && compressed->t == KG && kG(compressed)[2] == 1);
    CHECK(!okx(compressed));
    K expanded = d9(compressed);
    CHECK(expanded && expanded->t == KG && expanded->n == repeated->n);
    CHECK(memcmp(kG(repeated), kG(expanded), repeated->n) == 0);
    r0(expanded);
    r0(compressed);
    r0(repeated);

    /* Remote sync and async calls. */
    I timed = khpun("localhost", port, "a:pass word:more", 2000);
    CHECK(timed > 0);
    expect_long(k(timed, "2+2", (K)0), 4);
    kclose(timed);
    CHECK(khpunc("localhost", port, "", 100, 1) == -1);
    I h = khp("localhost", port);
    CHECK(h > 0);
    expect_long(k(h, "1+1", (K)0), 2);
    expect_long(k(h, "{x+y}", ki(2), kj(3), (K)0), 5);
    r = k(-h, "remote:41", (K)0);
    CHECK(r == (K)1);
    r0(r); /* Existing callers can still release the success flag. */
    expect_long(k(h, "remote+1", (K)0), 42);
    r = k(h, "flip ((`$\"c\"$enlist 0x80),`$\"c\"$enlist 0xff)!(10 20;30 40)", (K)0);
    CHECK(r && r->t == XT);
    K ipc_names = kK(r->k)[0];
    CHECK(ipc_names->t == KS && ipc_names->n == 2);
    CHECK((unsigned char)kS(ipc_names)[0][0] == 0x80 && kS(ipc_names)[0][1] == '\0');
    CHECK((unsigned char)kS(ipc_names)[1][0] == 0xff && kS(ipc_names)[1][1] == '\0');
    r0(r);
    r = k(h, "1+`a", (K)0);
    CHECK(r && r->t == -128 && strcmp(r->s, "type") == 0);
    r0(r);
    kclose(h);
    CHECK(k(h, "1+1", (K)0) == 0);
    CHECK(khp("localhost", 1) < 0);

#ifndef _WIN32
    check_vfs_capacity();
#endif
    puts("ok");
    return 0;
}
