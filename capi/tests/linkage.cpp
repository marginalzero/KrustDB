#include "krustdb-vfs.h"
#include "krustdb.h"

int main() {
    K vector = krustdb_new_vector(KJ, 1);
    if (!vector) return 1;
    kJ(vector)[0] = 42;
    K atom = vi(vector, 0);
    r0(vector);
    if (!atom) return 2;
    bool ok = atom->t == -KJ && atom->j == 42;
    r0(atom);
    return ok ? 0 : 3;
}
