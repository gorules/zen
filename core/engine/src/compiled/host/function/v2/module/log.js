// Observe enumerable data without invoking getters or user-defined toJSON.
// Serialize each argument independently so a cycle cannot lose other lines.
(value) => {
    const ancestors = new Set();
    function copy(item) {
        if (typeof item === "bigint") return String(item) + "n";
        if (item === null || typeof item !== "object") return item;
        if (ancestors.has(item)) return "[Circular]";
        ancestors.add(item);
        const array = Array.isArray(item);
        const result = array ? Object.setPrototypeOf([], null) : Object.create(null);
        if (array) result.length = item.length;
        for (const key of Object.keys(item)) {
            const descriptor = Object.getOwnPropertyDescriptor(item, key);
            if (!descriptor) continue;
            const child = "value" in descriptor ? descriptor.value : "[Accessor]";
            if (typeof child !== "function") result[key] = copy(child);
        }
        ancestors.delete(item);
        return result;
    }
    try {
        return JSON.stringify(copy(value)) ?? "";
    } catch {
        return '"[Unserializable]"';
    }
}
