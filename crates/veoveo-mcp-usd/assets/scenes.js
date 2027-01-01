// Use any already verified first-page pictures, then check as cards come into view.
veoveoGallery((ui) => {
  const sourceOf = ({ repository, branch, path, authoredCover }) => ({
    repository, branch, path, ...(authoredCover ? { authored_cover: true } : {}),
  });
  const keyOf = ({ repository, branch, path }) => `${repository}\0${branch}\0${path}`;
  const parentOf = (path) => path.split("/").slice(0, -1).join("/");
  const viewUrl = ({ repository, branch, path }) => {
    const parts = ["view", "lore", repository, branch, ...path.split("/")];
    return `/${parts.map((part, index) => index === 3 ? encodeURIComponent(part).replace(/^%40/, "@") : encodeURIComponent(part)).join("/")}`;
  };
  const itemOf = (scene) => {
    const { revision, path } = scene;
    if (!/^[a-f0-9]{64}$/.test(revision)) throw new Error("The scene has no exact revision.");
    const branch = `@${revision}`;
    const repository = scene.repository.id;
    const context = parentOf(path).split("/").slice(-3).join("/");
    return {
      key: keyOf({ repository, branch, path }),
      name: scene.name,
      kind: "scene",
      badge: scene.layer ? "Layer" : "",
      deferPreview: scene.indexing,
      authoredCover: scene.authoredCover,
      group: scene.repository.name,
      about: [context, ui.size(scene.size)].filter(Boolean).join(" · "),
      fields: { repository: scene.repository, revision, path, size: scene.size },
      repository,
      branch,
      revision,
      path,
    };
  };
  const sourceFrom = (args) => {
    const { previewRepository: repository, previewRef: branch, previewPath: path } = args;
    if (typeof repository !== "string" || !/^[a-zA-Z0-9_-]{1,128}$/.test(repository)) return null;
    if (typeof branch !== "string" || !/^@[a-f0-9]{64}$/.test(branch)) return null;
    if (typeof path !== "string" || !/\.usd[acz]?$/i.test(path) || /[\\\x00-\x1f\x7f]/.test(path)) return null;
    if (path.split("/").some((part) => !part || part === "." || part === "..")) return null;
    return { repository, branch, path };
  };
  let initialList = true;
  return {
    title: "USD scenes",
    aspect: "16 / 9",
    placeholder: "Search scenes",
    remoteSearch: true,
    refresh: true,
    recheckAfter: 60000,
    modes: [{ value: "scenes", label: "Scenes" }, { value: "layers", label: "All USD layers" }],
    list: async ({ search, cursor, mode }) => {
      const asked = { metadata_only: true };
      if (mode === "layers") asked.include_layers = true;
      if (search) asked.search = search;
      if (cursor != null) asked.cursor = cursor;
      if (initialList && !asked.include_layers && !search && cursor == null) asked.ready_previews = 8;
      initialList = false;
      const { scenes = [], nextCursor, indexing, restart, incomplete } = await ui.tool("list_scenes", asked);
      if (restart) return { restart: true };
      const items = scenes.map(itemOf);
      return {
        items,
        pictures: scenes.flatMap((scene, index) => scene.picture
          ? [{ ...scene.picture, key: items[index].key }] : []),
        nextCursor,
        notice: incomplete ? "Some collections are unavailable. Showing the scenes that could be verified." : "",
        recheckAfter: indexing ? 2500 : incomplete ? 10000 : undefined,
        empty: search ? "No scenes match this search." : "No published scenes are available.",
      };
    },
    thumbnails: async (items, size) => {
      const { thumbnails } = await ui.tool("thumbnails", { stages: items.map(sourceOf), size });
      return thumbnails;
    },
    thumbnail: (item, size) => ui.tool("preview_thumbnail", { stage: sourceOf(item), size }, ui.PICTURE_TIMEOUT),
    open: viewUrl,
    openLabel: "Open in USD viewer",
    related: (item) => {
      if (!item.revision) return null;
      const args = new URLSearchParams({
        view: "files", repository: item.repository, revision: item.revision,
        branch: item.branch, path: parentOf(item.path),
      });
      return { label: "Related files", url: `/apps/repo/activity?${args}` };
    },
    location: {
      encode: (item) => ({ previewRepository: item.repository, previewRef: item.branch, previewPath: item.path }),
      key: (args) => {
        const source = sourceFrom(args);
        return source && keyOf(source);
      },
      resolve: async (args) => {
        const source = sourceFrom(args);
        if (!source) return null;
        const { scenes = [] } = await ui.tool("list_scenes", { ...source, metadata_only: true });
        return scenes.length ? itemOf(scenes[0]) : null;
      },
    },
  };
});
