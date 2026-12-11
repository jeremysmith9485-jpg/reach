// Minimal CComPtr replacement so the driver builds without the ATL component.
// Only the subset used by Driver.cpp (XmlLite / IStream smart pointers) is provided.
#pragma once
#include <unknwn.h>

template <class T>
class CComPtr {
public:
    CComPtr() noexcept : p(nullptr) {}
    CComPtr(T* lp) noexcept : p(lp) { if (p) p->AddRef(); }
    CComPtr(const CComPtr& o) noexcept : p(o.p) { if (p) p->AddRef(); }
    ~CComPtr() { if (p) p->Release(); }
    CComPtr& operator=(const CComPtr& o) noexcept {
        if (o.p) o.p->AddRef();
        if (p) p->Release();
        p = o.p;
        return *this;
    }
    operator T*() const noexcept { return p; }
    T* operator->() const noexcept { return p; }
    T** operator&() noexcept { return &p; }
    bool operator!() const noexcept { return p == nullptr; }
    void Release() noexcept { if (p) { p->Release(); p = nullptr; } }
    T* p;
};
