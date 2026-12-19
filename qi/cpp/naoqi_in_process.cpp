// Calls to NAOqi's modules in place, through their own libqi objects (feature `naoqi-in-process`).
//
// A module of NAOqi is a C++ object of this process, and NAOqi gives each one a libqi object
// (`ALModuleCore::asObject`) whose methods are the module's C++ member functions. This bridge
// calls them directly, with `GenericObject::metaCall` and `MetaCallType_Direct`: the arguments are
// built as the very C++ types the method takes (from its signature: `std::string`,
// `std::vector<float>`...), the method runs on the calling thread, and its result is read where it
// lies, by pointers to its storage. Nothing is encoded, no `ALValue` is made, no socket or thread is
// crossed.
//
// The values cross the C boundary as a flat list of nodes, in pre-order (a list node is followed by
// its items, a map node by its keys and values, a dynamic node by its content); strings and raw
// buffers are pointers and lengths, borrowed from the Rust caller (arguments) or from the result,
// alive until `qi_rs_inproc_result_free`.
//
// Built against libqi 2.1 (`qitype`, the libqi of NAOqi 2.1), the libqi of the NAOqi SDK.

#include <alcommon/albroker.h>
#include <alcommon/almodulecore.h>
#include <boost/shared_ptr.hpp>
#include <qitype/anyfunction.hpp>
#include <qitype/anyobject.hpp>
#include <qitype/anyvalue.hpp>
#include <qitype/metaobject.hpp>
#include <qitype/signature.hpp>
#include <qitype/typeinterface.hpp>

#include <cstring>
#include <deque>
#include <exception>
#include <map>
#include <sstream>
#include <stdexcept>
#include <string>
#include <vector>

extern "C" {
void* qi_rs_naoqi_broker();
void qi_rs_naoqi_broker_release(void* broker);

// One node of a value; the layout of `Node` in `src/module/naoqi/in_process.rs`.
struct QiRsNode {
  int32_t kind;
  int32_t bits;     // ints: their size in bits; floats: 32 or 64
  int64_t i;        // bools and ints (unsigned ones as their bits)
  double f;         // floats
  const void* data; // the bytes of a string or a raw buffer
  size_t len;       // bytes of a string or raw buffer; items of a list or tuple; pairs of a map
};
}

namespace {

enum Kind {
  K_VOID = 0,
  K_BOOL = 1,
  K_INT = 2,
  K_UINT = 3,
  K_FLOAT = 4,
  K_STRING = 5,
  K_RAW = 6,
  K_LIST = 7,
  K_MAP = 8,
  K_TUPLE = 9,
  K_DYNAMIC = 10,
  K_OBJECT = 11,
  K_OTHER = 12,
};

void writeError(char* error, size_t len, const std::string& message) {
  if (!error || !len)
    return;
  size_t n = message.size() < len - 1 ? message.size() : len - 1;
  std::memcpy(error, message.data(), n);
  error[n] = 0;
}

struct Object {
  qi::AnyObject object;
  std::string name;
};

// The result of a call: the value the method returned (owned), and its nodes once read.
struct Result {
  qi::AnyReference value;
  bool flattened;
  std::vector<QiRsNode> nodes;
  std::deque<std::string> strings;  // strings whose type lends them only for a while
  Result() : flattened(false) {}
  ~Result() {
    if (value.isValid())
      value.destroy();
  }
};

QiRsNode node(int32_t kind) {
  QiRsNode n;
  n.kind = kind;
  n.bits = 0;
  n.i = 0;
  n.f = 0.0;
  n.data = 0;
  n.len = 0;
  return n;
}

void flatten(qi::AnyReference v, Result& r) {  // a copy: the accessors of 2.1 are not const
  if (!v.isValid()) {
    r.nodes.push_back(node(K_VOID));
    return;
  }
  qi::TypeInterface* type = v.type();
  switch (v.kind()) {
    case qi::TypeKind_Void:
      r.nodes.push_back(node(K_VOID));
      break;
    case qi::TypeKind_Int: {
      qi::IntTypeInterface* t = static_cast<qi::IntTypeInterface*>(type);
      QiRsNode n = node(t->size() == 0 ? K_BOOL : (t->isSigned() ? K_INT : K_UINT));
      n.bits = static_cast<int32_t>(t->size() * 8);
      n.i = t->get(v.rawValue());
      r.nodes.push_back(n);
      break;
    }
    case qi::TypeKind_Float: {
      qi::FloatTypeInterface* t = static_cast<qi::FloatTypeInterface*>(type);
      QiRsNode n = node(K_FLOAT);
      n.bits = static_cast<int32_t>(t->size() * 8);
      n.f = t->get(v.rawValue());
      r.nodes.push_back(n);
      break;
    }
    case qi::TypeKind_String: {
      qi::StringTypeInterface* t = static_cast<qi::StringTypeInterface*>(type);
      qi::StringTypeInterface::ManagedRawString s = t->get(v.rawValue());
      QiRsNode n = node(K_STRING);
      if (s.second) {
        // a string made for the occasion: kept here, its maker's copy released
        r.strings.push_back(std::string(s.first.first, s.first.second));
        s.second(s.first);
        n.data = r.strings.back().data();
        n.len = r.strings.back().size();
      } else {
        n.data = s.first.first;
        n.len = s.first.second;
      }
      r.nodes.push_back(n);
      break;
    }
    case qi::TypeKind_Raw: {
      std::pair<char*, size_t> raw = static_cast<qi::RawTypeInterface*>(type)->get(v.rawValue());
      QiRsNode n = node(K_RAW);
      n.data = raw.first;
      n.len = raw.second;
      r.nodes.push_back(n);
      break;
    }
    case qi::TypeKind_List:
    case qi::TypeKind_VarArgs: {
      qi::AnyReferenceVector items = v.asListValuePtr();
      QiRsNode n = node(K_LIST);
      n.len = items.size();
      r.nodes.push_back(n);
      for (size_t i = 0; i < items.size(); ++i)
        flatten(items[i], r);
      break;
    }
    case qi::TypeKind_Map: {
      std::map<qi::AnyReference, qi::AnyReference> items = v.asMapValuePtr();
      QiRsNode n = node(K_MAP);
      n.len = items.size();
      r.nodes.push_back(n);
      for (std::map<qi::AnyReference, qi::AnyReference>::iterator it = items.begin();
           it != items.end(); ++it) {
        flatten(it->first, r);
        flatten(it->second, r);
      }
      break;
    }
    case qi::TypeKind_Tuple: {
      qi::AnyReferenceVector items = v.asTupleValuePtr();
      QiRsNode n = node(K_TUPLE);
      n.len = items.size();
      r.nodes.push_back(n);
      for (size_t i = 0; i < items.size(); ++i)
        flatten(items[i], r);
      break;
    }
    case qi::TypeKind_Dynamic: {
      QiRsNode n = node(K_DYNAMIC);
      n.len = 1;
      r.nodes.push_back(n);
      flatten(v.content(), r);
      break;
    }
    case qi::TypeKind_Object:
      r.nodes.push_back(node(K_OBJECT));
      break;
    default:
      r.nodes.push_back(node(K_OTHER));
      break;
  }
}

// An owned value, destroyed with its scope unless released.
struct Owned {
  qi::AnyReference ref;
  explicit Owned(const qi::AnyReference& r) : ref(r) {}
  ~Owned() {
    if (ref.isValid())
      ref.destroy();
  }
  qi::AnyReference release() {
    qi::AnyReference r = ref;
    ref = qi::AnyReference();
    return r;
  }

 private:
  Owned(const Owned&);
  Owned& operator=(const Owned&);
};

qi::TypeInterface* typeOfSignature(const std::string& signature) {
  qi::TypeInterface* type = qi::TypeInterface::fromSignature(qi::Signature(signature));
  if (!type)
    throw std::runtime_error("libqi has no type for the signature " + signature);
  return type;
}

const QiRsNode& next(const QiRsNode*& n, const QiRsNode* end) {
  if (n == end)
    throw std::runtime_error("the arguments end too early");
  return *n++;
}

qi::AnyReference build(qi::TypeInterface* type, const QiRsNode*& n, const QiRsNode* end);

// A value of the type its node describes, for a dynamic parameter (an `ALValue`, `m`).
qi::AnyReference buildNatural(const QiRsNode*& n, const QiRsNode* end) {
  const QiRsNode& node = *n;
  switch (node.kind) {
    case K_VOID:
      ++n;
      return qi::AnyReference();
    case K_DYNAMIC:
      ++n;
      return buildNatural(n, end);
    case K_BOOL:
      return build(typeOfSignature("b"), n, end);
    case K_INT:
      return build(typeOfSignature(node.i >= -2147483648LL && node.i <= 2147483647LL ? "i" : "l"),
                   n, end);
    case K_UINT:
      return build(typeOfSignature(static_cast<uint64_t>(node.i) <= 4294967295ULL ? "I" : "L"), n,
                   end);
    case K_FLOAT:
      return build(typeOfSignature(node.bits == 64 ? "d" : "f"), n, end);
    case K_STRING:
      return build(typeOfSignature("s"), n, end);
    case K_RAW:
      return build(typeOfSignature("r"), n, end);
    case K_LIST:
    case K_TUPLE:
      return build(typeOfSignature("[m]"), n, end);
    case K_MAP:
      return build(typeOfSignature("{mm}"), n, end);
    default:
      throw std::runtime_error("an object cannot be passed in place");
  }
}

const char* kindName(int32_t kind) {
  switch (kind) {
    case K_VOID: return "nothing";
    case K_BOOL: return "a bool";
    case K_INT:
    case K_UINT: return "an int";
    case K_FLOAT: return "a float";
    case K_STRING: return "a string";
    case K_RAW: return "a raw buffer";
    case K_LIST: return "a list";
    case K_MAP: return "a map";
    case K_TUPLE: return "a tuple";
    default: return "an object";
  }
}

std::runtime_error mismatch(qi::TypeInterface* type, int32_t kind) {
  return std::runtime_error(std::string(kindName(kind)) + " where the method takes " +
                            qi::Signature(type->signature()).toString());
}

// A value of `type` (owned) from the nodes at `n`, which it consumes.
qi::AnyReference build(qi::TypeInterface* type, const QiRsNode*& n, const QiRsNode* end) {
  if (n != end && n->kind == K_DYNAMIC) {
    ++n;  // a dynamic value: its content
    return build(type, n, end);
  }
  if (type->kind() == qi::TypeKind_Dynamic) {
    Owned inner(buildNatural(n, end));
    Owned r((qi::AnyReference(type)));
    if (inner.ref.isValid())
      r.ref.setDynamic(inner.ref);
    return r.release();
  }
  const QiRsNode& node = next(n, end);
  Owned r((qi::AnyReference(type)));
  switch (type->kind()) {
    case qi::TypeKind_Int:
      if (node.kind == K_BOOL || node.kind == K_INT)
        r.ref.setInt(node.i);
      else if (node.kind == K_UINT)
        r.ref.setUInt(static_cast<uint64_t>(node.i));
      else
        throw mismatch(type, node.kind);
      break;
    case qi::TypeKind_Float:
      if (node.kind == K_FLOAT)
        r.ref.setDouble(node.f);
      else if (node.kind == K_INT || node.kind == K_BOOL)
        r.ref.setDouble(static_cast<double>(node.i));
      else if (node.kind == K_UINT)
        r.ref.setDouble(static_cast<double>(static_cast<uint64_t>(node.i)));
      else
        throw mismatch(type, node.kind);
      break;
    case qi::TypeKind_String:
      if (node.kind != K_STRING)
        throw mismatch(type, node.kind);
      r.ref.setString(std::string(static_cast<const char*>(node.data), node.len));
      break;
    case qi::TypeKind_Raw:
      if (node.kind != K_RAW && node.kind != K_STRING)
        throw mismatch(type, node.kind);
      r.ref.setRaw(static_cast<const char*>(node.data), node.len);
      break;
    case qi::TypeKind_List:
    case qi::TypeKind_VarArgs: {
      if (node.kind != K_LIST && node.kind != K_TUPLE)
        throw mismatch(type, node.kind);
      qi::TypeInterface* element = static_cast<qi::ListTypeInterface*>(type)->elementType();
      for (size_t i = 0; i < node.len; ++i) {
        Owned item(build(element, n, end));
        r.ref._append(item.ref);
      }
      break;
    }
    case qi::TypeKind_Map: {
      if (node.kind != K_MAP)
        throw mismatch(type, node.kind);
      qi::MapTypeInterface* map = static_cast<qi::MapTypeInterface*>(type);
      for (size_t i = 0; i < node.len; ++i) {
        Owned key(build(map->keyType(), n, end));
        Owned value(build(map->elementType(), n, end));
        r.ref._insert(key.ref, value.ref);
      }
      break;
    }
    case qi::TypeKind_Tuple: {
      if (node.kind != K_TUPLE && node.kind != K_LIST)
        throw mismatch(type, node.kind);
      std::vector<qi::TypeInterface*> members =
          static_cast<qi::StructTypeInterface*>(type)->memberTypes();
      if (members.size() != node.len) {
        std::ostringstream message;
        message << node.len << " items where the method takes a tuple of " << members.size();
        throw std::runtime_error(message.str());
      }
      std::vector<qi::AnyReference> items;
      try {
        for (size_t i = 0; i < members.size(); ++i)
          items.push_back(build(members[i], n, end));
        r.ref.setTuple(items);
      } catch (...) {
        for (size_t i = 0; i < items.size(); ++i)
          items[i].destroy();
        throw;
      }
      for (size_t i = 0; i < items.size(); ++i)
        items[i].destroy();
      break;
    }
    default:
      throw std::runtime_error("the method takes a parameter of signature " +
                               qi::Signature(type->signature()).toString() +
                               ", which cannot be passed in place");
  }
  return r.release();
}

}  // namespace

extern "C" {

// The libqi object of NAOqi's module `name`, if it lives in this process; null with an error
// otherwise. Free it with `qi_rs_inproc_object_free`.
void* qi_rs_inproc_module(const char* name, char* error, size_t errorLen) {
  try {
    void* attached = qi_rs_naoqi_broker();
    if (!attached) {
      writeError(error, errorLen, "not in the process of NAOqi (no broker attached)");
      return 0;
    }
    boost::shared_ptr<AL::ALBroker> broker =
        *static_cast<boost::shared_ptr<AL::ALBroker>*>(attached);
    qi_rs_naoqi_broker_release(attached);
    boost::shared_ptr<AL::ALModuleCore> module = broker->getModuleByName(name);
    if (!module) {
      writeError(error, errorLen, std::string("no module ") + name + " in this process");
      return 0;
    }
    qi::AnyObject object = module->asObject();
    if (!object) {
      writeError(error, errorLen, std::string("the module ") + name + " has no libqi object");
      return 0;
    }
    Object* o = new Object;
    o->object = object;
    o->name = name;
    return o;
  } catch (const std::exception& e) {
    writeError(error, errorLen, e.what());
  } catch (...) {
    writeError(error, errorLen, "unknown C++ exception");
  }
  return 0;
}

void qi_rs_inproc_object_free(void* object) { delete static_cast<Object*>(object); }

// The identifier of the method `name::(params)` of the object, its return signature written to
// `ret`; -1 with the overloads it has in `error` when it has none of these parameters.
int64_t qi_rs_inproc_method(void* object, const char* name, const char* params, char* ret,
                            size_t retLen, char* error, size_t errorLen) {
  try {
    Object* o = static_cast<Object*>(object);
    std::vector<qi::MetaMethod> methods = o->object.metaObject().findMethod(name);
    std::ostringstream found;
    for (size_t i = 0; i < methods.size(); ++i) {
      if (methods[i].parametersSignature().toString() == params) {
        writeError(ret, retLen, methods[i].returnSignature().toString());
        return methods[i].uid();
      }
      found << (i ? ", " : "") << methods[i].parametersSignature().toString() << " -> "
            << methods[i].returnSignature().toString();
    }
    writeError(error, errorLen,
               o->name + "." + name + " has no overload of parameters " + params +
                   (methods.empty() ? std::string(" (no method of this name)")
                                    : " (it has " + found.str() + ")"));
  } catch (const std::exception& e) {
    writeError(error, errorLen, e.what());
  } catch (...) {
    writeError(error, errorLen, "unknown C++ exception");
  }
  return -1;
}

// Calls the method `id`, of parameter signature `params`, with the arguments `args` (the nodes of
// `count` values); 0 and the result in `*result` (free with `qi_rs_inproc_result_free`), or -1
// with an error.
int qi_rs_inproc_call(void* object, uint32_t id, const char* params, const QiRsNode* args,
                      size_t nodes, size_t count, void** result, char* error, size_t errorLen) {
  try {
    Object* o = static_cast<Object*>(object);
    const qi::Signature signature(params);
    const qi::SignatureVector& types = signature.children();
    if (types.size() != count) {
      std::ostringstream message;
      message << count << " arguments where the method takes " << types.size();
      throw std::runtime_error(message.str());
    }
    qi::GenericFunctionParameters parameters;
    const QiRsNode* n = args;
    const QiRsNode* end = args + nodes;
    try {
      for (size_t i = 0; i < types.size(); ++i)
        parameters.push_back(build(typeOfSignature(types[i].toString()), n, end));
      if (n != end)
        throw std::runtime_error("the arguments do not end where the parameters do");
    } catch (...) {
      for (size_t i = 0; i < parameters.size(); ++i)
        parameters[i].destroy();
      throw;
    }
    qi::Future<qi::AnyReference> call =
        o->object.metaCall(id, parameters, qi::MetaCallType_Direct);
    call.wait();
    for (size_t i = 0; i < parameters.size(); ++i)
      parameters[i].destroy();
    if (call.hasError()) {
      writeError(error, errorLen, call.error());
      return -1;
    }
    Result* r = new Result;
    r->value = call.value();
    *result = r;
    return 0;
  } catch (const std::exception& e) {
    writeError(error, errorLen, e.what());
  } catch (...) {
    writeError(error, errorLen, "unknown C++ exception");
  }
  return -1;
}

// The nodes of a result, read once (pointers into the result, alive until it is freed).
size_t qi_rs_inproc_result_nodes(void* result, const QiRsNode** nodes) {
  Result* r = static_cast<Result*>(result);
  if (!r->flattened) {
    flatten(r->value, *r);
    r->flattened = true;
  }
  *nodes = r->nodes.empty() ? 0 : &r->nodes[0];
  return r->nodes.size();
}

void qi_rs_inproc_result_free(void* result) { delete static_cast<Result*>(result); }

}  // extern "C"
