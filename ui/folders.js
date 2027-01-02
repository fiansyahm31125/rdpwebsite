/**
 * Folders of the connection list. They are kept among the saved connections, as items of type
 * "folder", so that both are always stored together and an empty folder is not forgotten.
 * A connection names its folder in folderId.
 */
export const isFolder = item => item?.type === 'folder';

export const splitItems = items => ({
  folders: items.filter(isFolder),
  profiles: items.filter(item => !isFolder(item)),
});

/** The folders, each with its connections, and the connections outside any known folder. */
export function groupByFolder(profiles, folders) {
  const groups = [...folders]
    .sort((a, b) => a.name.localeCompare(b.name, undefined, { numeric: true, sensitivity: 'base' }))
    .map(folder => ({ folder, profiles: profiles.filter(profile => profile.folderId === folder.id) }));
  const known = new Set(folders.map(folder => folder.id));
  return { groups, loose: profiles.filter(profile => !known.has(profile.folderId)) };
}

/** Puts a connection in a folder, or outside all of them with an empty id. */
export function moveToFolder(profiles, profileId, folderId) {
  const current = profiles.find(profile => profile.id === profileId);
  if (!current || (current.folderId || '') === folderId) return profiles;
  return profiles.map(profile => (profile.id === profileId ? { ...profile, folderId } : profile));
}

/** Why a folder cannot have this name, or an empty text when it can. */
export function folderNameError(name, folders, id) {
  const wanted = name.trim().toLowerCase();
  if (!wanted) return 'Nama folder wajib diisi.';
  return folders.some(folder => folder.id !== id && folder.name.trim().toLowerCase() === wanted)
    ? 'Sudah ada folder dengan nama ini.' : '';
}
