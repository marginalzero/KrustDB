/* The KrustDB C interface: a k.h-compatible subset.
 *
 * K objects have the k.h layout, so the usual accessors work. A new object
 * has one reference: r1 adds one, r0 drops one and frees the object with its
 * children when none remain. Arguments passed to k() are consumed; arguments
 * to dot() are borrowed. Symbols (S) are interned and never freed.
 *
 * k(0, source, ...) evaluates source in this process's embedded engine; with
 * arguments, source names a function that is applied to them. A q error
 * comes back as an object of type -128 whose s field is the message. For a
 * connection handle from khp, k(h, ...) is a synchronous call and k(-h, ...)
 * an asynchronous one returning a success flag (do not release it); a broken connection returns (K)0.
 *
 * Stack budget: embedded evaluation defaults to a 1 MiB stack guard before
 * signaling 'stack, so threads calling into libkrustdb should have at least
 * 2 MiB of stack space for deep recursion.
 */
#ifndef KRUSTDB_H
#define KRUSTDB_H
#include <stdarg.h>

typedef char *S;
typedef unsigned char G;
typedef short H;
typedef int I;
typedef long long J;
typedef float E;
typedef double F;
typedef char C;

typedef struct k0 {
    signed char m, a, t;
    C u;
    I r;
    union {
        G g; H h; I i; J j; E e; F f; S s;
        struct k0 *k;
        struct { J n; G G0[1]; };
    };
} *K;

/* A GUID: sixteen bytes. */
typedef struct { G g[16]; } U;

#define KB 1
#define UU 2
#define KG 4
#define KI 6
#define KJ 7
#define KC 10
#define KS 11
#define KP 12
#define KD 14
#define XT 98
#define XD 99

#define kG(x) ((x)->G0)
#define kC(x) kG(x)
#define kI(x) ((I *)kG(x))
#define kJ(x) ((J *)kG(x))
#define kS(x) ((S *)kG(x))
#define kK(x) ((K *)kG(x))
/* A GUID atom's value and a GUID vector's items both start at kG. */
#define kU(x) ((U *)kG(x))

#ifdef __cplusplus
extern "C" {
#endif

K knk(I count, ...);
K vaknk(I count, va_list args);
K vak(I handle, const S source, va_list args);
K ee(K x);
K orr(const S message);
K kg(I value);
K kh(I value);
K ke(F value);
K kf(F value);
K kz(F value);
K kt(I value);
K k(I handle, const S source, ...);
/* Keep the callback code loaded for the lifetime of every resulting K. */
K dl(void *entry, J arity);
#ifndef _WIN32
/* Register a readable descriptor on the native extension event loop. */
K sd1(I descriptor, K (*callback)(I));
void sd0(I descriptor);
void sd0x(I descriptor, I close_descriptor);
#endif
K dot(K function, K args);
K r1(K x);
void r0(K x);

/* Update *list and return its new address. jk transfers one reference to item;
   jv borrows its argument. js takes an interned symbol as returned by ss/sn. */
K ja(K *list, const void *item);
K js(K *list, S symbol);
K jk(K *list, K item);
K jv(K *list, K vector);
I ymd(I year, I month, I day);
I dj(I days);
K vi(K x, J index);
K vk(K list);
K knt(J count, K table);
K ktd(K keyed);
K ka(I type);
K kb(I x);
K kc(I x);
K ki(I x);
K kj(J x);
K kd(I x);
K ku(U x);
K ks(S x);
K ktj(I type, J x);
K kp(S x);
K kpn(S x, J n);
K ktn(I type, J n);
K xD(K keys, K values);
K xT(K dict);
K krr(const S message);
S ss(S x);
S sn(S x, I n);

/* Snapshot [live K bytes, reserved K bytes, peak reserved K bytes] or,
   for mode 1 on the main thread, [interned symbols, string bytes]. */
K m4(I mode);
void m9(void);
J gc(J level);
I setm(I mode);
K sslInfo(K x);
I khp(const S host, I port);
I khpun(const S host, I port, const S credentials, I timeout_ms);
/* flags 0 for TCP, 2 for TLS. Extended (1 TB) frames are unsupported. */
I khpunc(const S host, I port, const S credentials, I timeout_ms, I flags);
I khpu(const S host, I port, const S credentials);
void kclose(I handle);

I okx(K bytes);
K b9(I mode, K x);
K d9(K x);

#ifdef __cplusplus
}
#endif

/* Descriptive source aliases for the k.h functions above. These refer to
   the same entry points, including when taking a function address. */
#define krustdb_append_atom ja
#define krustdb_append_symbol js
#define krustdb_append_object jk
#define krustdb_append_vector jv

#define krustdb_date_from_ymd ymd
#define krustdb_date_to_ymd dj
#define krustdb_index_value vi
#define krustdb_squeeze_list vk
#define krustdb_key_table knt
#define krustdb_unkey_table ktd

#define krustdb_retain r1
#define krustdb_release r0
#define krustdb_intern_symbol ss
#define krustdb_intern_symbol_n sn

#define krustdb_new_atom ka
#define krustdb_new_bool kb
#define krustdb_new_guid ku
#define krustdb_new_byte kg
#define krustdb_new_short kh
#define krustdb_new_int ki
#define krustdb_new_long kj
#define krustdb_new_real ke
#define krustdb_new_float kf
#define krustdb_new_char kc
#define krustdb_new_symbol ks
#define krustdb_new_date kd
#define krustdb_new_datetime kz
#define krustdb_new_time kt
#define krustdb_new_typed_long ktj

#define krustdb_new_string kp
#define krustdb_new_string_n kpn
#define krustdb_new_vector ktn
#define krustdb_new_list knk
#define krustdb_new_list_va vaknk
#define krustdb_new_dictionary xD
#define krustdb_new_table xT

#define krustdb_evaluate k
#define krustdb_evaluate_va vak
#define krustdb_apply_function dot
#define krustdb_set_error krr
#define krustdb_set_os_error orr
#define krustdb_result_or_error ee

#define krustdb_connect khp
#define krustdb_connect_with_credentials khpu
#define krustdb_close_connection kclose
#define krustdb_validate_ipc_frame okx
#define krustdb_serialize_ipc b9
#define krustdb_deserialize_ipc d9

#endif
