/* C owns variadic argument traversal. The Rust evaluator consumes each argument. */
#ifdef KRUSTDB_C_SHIMS
#define k krustdb_c_k
#define vak krustdb_c_vak
#define knk krustdb_c_knk
#define vaknk krustdb_c_vaknk
#endif
#include "../include/krustdb.h"
#include <limits.h>
#include <stdlib.h>

extern K krustdb_k(int handle, const char *source, K *args, int count);

K vak(I handle, const S source, va_list ap) {
    va_list scan;
    va_copy(scan, ap);
    size_t count = 0;
    while (va_arg(scan, K) != NULL) ++count;
    va_end(scan);
    K local[8];
    K *args = count <= 8 ? local : count <= INT_MAX ? calloc(count,sizeof(K)) : NULL;
    if (args == NULL) {
        for (size_t i = 0; i < count; ++i) r0(va_arg(ap,K));
        return krr("wsfull");
    }
    for (size_t i = 0; i < count; ++i) args[i] = va_arg(ap,K);
    K result = krustdb_k(handle,source,args,(int)count);
    if (args != local) free(args);
    return result;
}

K k(I handle, const S source, ...) {
    va_list ap;
    va_start(ap,source);
    K result = vak(handle,source,ap);
    va_end(ap);
    return result;
}

K vaknk(I count, va_list ap) {
    if (count < 0) return krr("length");
    K result = ktn(0,count);
    for (I i = 0; i < count; ++i) kK(result)[i] = va_arg(ap,K);
    return result;
}

K knk(I count, ...) {
    va_list ap;
    va_start(ap,count);
    K result = vaknk(count,ap);
    va_end(ap);
    return result;
}

K krustdb_dispatch_native(void (*fn)(void), size_t argc, K *args) {
    switch (argc) {
    case 0: return ((K (*)(void))fn)();
    case 1: return ((K (*)(K))fn)(args[0]);
    case 2: return ((K (*)(K, K))fn)(args[0], args[1]);
    case 3: return ((K (*)(K, K, K))fn)(args[0], args[1], args[2]);
    case 4: return ((K (*)(K, K, K, K))fn)(args[0], args[1], args[2], args[3]);
    case 5: return ((K (*)(K, K, K, K, K))fn)(args[0], args[1], args[2], args[3], args[4]);
    case 6: return ((K (*)(K, K, K, K, K, K))fn)(args[0], args[1], args[2], args[3], args[4], args[5]);
    case 7: return ((K (*)(K, K, K, K, K, K, K))fn)(args[0], args[1], args[2], args[3], args[4], args[5], args[6]);
    case 8: return ((K (*)(K, K, K, K, K, K, K, K))fn)(args[0], args[1], args[2], args[3], args[4], args[5], args[6], args[7]);
    default: return krr("rank");
    }
}
