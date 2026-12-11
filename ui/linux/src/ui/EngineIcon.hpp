#ifndef DATAGREP_ENGINE_ICON_HPP
#define DATAGREP_ENGINE_ICON_HPP

#include <QColor>
#include <QIcon>
#include <QList>
#include <QString>
#include <QStringList>

namespace dg {

// One engine as the connection form describes it, from datagrep_engines_json.
struct Engine {
    QString id;
    QString displayName;
    QString scheme;       // canonical scheme, e.g. "postgres://"
    QStringList aliases;  // other spellings a pasted URL may use
    QString tlsScheme;    // scheme when TLS is on, or empty
    int defaultPort;      // -1 for none
    bool fileBased;
    QString databaseLabel;
    QString databasePlaceholder;
    bool installed;    // false for a sidecar engine whose binary is missing
    bool installable;  // datagrep_engine_install_json can download it
};

// In picker order, read once from the core.
const QList<Engine>& engines();

const Engine* engineById(const QString& id);

// The list is read once, so an install during this run is recorded here.
bool engineInstalled(const Engine& e);
void markEngineInstalled(const QString& id);

QString canonicalDriverId(const QString& id);

// "postgres" -> "PostgreSQL". Unknown ids are echoed back unchanged.
QString engineDisplayName(const QString& driverId);

QIcon engineIcon(const QString& driverId, const QColor& marker = QColor());

}  // namespace dg

#endif  // DATAGREP_ENGINE_ICON_HPP
